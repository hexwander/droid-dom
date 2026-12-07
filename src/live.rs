use crate::adb::{
    AdbDeviceInfo, DaemonClient, PrivilegeMode, atomic_write_file, check_agent_ok,
    daemon_auth_token, ensure_video_forward_port, invalidate_device_caches,
    list_adb_devices_detailed, resolve_serial, sanitize_serial_for_filename, validate_serial,
};
use crate::cdp;
use crate::compiler::{PersistedSessionState, RawSnapshot, compile_semantic_dom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum UiMode {
    /// Zero-UI headless unless a Live Deck session is already open
    Auto,
    /// Strict zero-UI headless mode (skips all UI telemetry & video streaming; pure sub-10ms speed)
    Headless,
    /// Visual mode: auto-launches the detached 60fps desktop overlay if not already open
    Visual,
}

#[allow(dead_code)]
pub const DEFAULT_LIVE_UI_PORT: u16 = 27980;
const LIVE_DECK_HTML: &str = include_str!("live_deck.html");

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_HEADERS: usize = 64;
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
const MAX_WS_CLIENT_FRAME_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;
const CLIENT_CONTROL_QUEUE_CAP: usize = 64;
const CLIENT_VIDEO_QUEUE_CAP: usize = 12;
const MAX_CACHED_GOP_FRAMES: usize = 60;
const LAUNCH_FAILURE_COOLDOWN_SECS: u64 = 30;
const DISMISSED_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_HUB_LOGS: usize = 200;
const MIN_STREAM_MAX_EDGE: u32 = 480;
const MAX_STREAM_MAX_EDGE: u32 = 2160;
const MIN_STREAM_BITRATE: u32 = 500_000;
const MAX_STREAM_BITRATE: u32 = 12_000_000;
const MIN_STREAM_FPS: u32 = 10;
const MAX_STREAM_FPS: u32 = 60;

fn default_true() -> bool {
    true
}
fn default_quality_preset() -> String {
    "balanced".into()
}
fn default_max_edge() -> u32 {
    1080
}
fn default_bitrate() -> u32 {
    4_000_000
}
fn default_fps() -> u32 {
    60
}
fn default_wifi_port() -> u16 {
    5555
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct UserPrefs {
    #[serde(default)]
    pinned: bool,
    #[serde(default = "default_true")]
    mouse_shortcuts: bool,
    #[serde(default = "default_quality_preset")]
    quality_preset: String,
    #[serde(default = "default_max_edge")]
    max_edge: u32,
    #[serde(default = "default_bitrate")]
    bitrate: u32,
    #[serde(default = "default_fps")]
    fps: u32,
    #[serde(default = "default_wifi_port")]
    wifi_port: u16,
}

impl Default for UserPrefs {
    fn default() -> Self {
        Self {
            pinned: false,
            mouse_shortcuts: true,
            quality_preset: default_quality_preset(),
            max_edge: default_max_edge(),
            bitrate: default_bitrate(),
            fps: default_fps(),
            wifi_port: default_wifi_port(),
        }
    }
}

impl UserPrefs {
    fn sanitized(mut self) -> Self {
        let (preset, max_edge, bitrate, fps) = normalize_stream_quality(
            None,
            Some(self.max_edge),
            Some(self.bitrate),
            Some(self.fps),
            &UserPrefs::default(),
        );
        self.quality_preset = preset;
        self.max_edge = max_edge;
        self.bitrate = bitrate;
        self.fps = fps;
        if self.wifi_port == 0 {
            self.wifi_port = default_wifi_port();
        }
        self
    }

    fn to_json_response(&self) -> Value {
        json!({
            "ok": true,
            "pinned": self.pinned,
            "mouseShortcuts": self.mouse_shortcuts,
            "qualityPreset": self.quality_preset,
            "maxEdge": self.max_edge,
            "bitrate": self.bitrate,
            "fps": self.fps,
            "wifiPort": self.wifi_port
        })
    }
}

fn preset_quality_tuple(preset: &str) -> Option<(u32, u32, u32)> {
    match preset.trim().to_ascii_lowercase().as_str() {
        "eco" => Some((720, 1_500_000, 30)),
        "balanced" => Some((1080, 4_000_000, 60)),
        "hd" => Some((1440, 8_000_000, 60)),
        _ => None,
    }
}

fn classify_quality_preset(max_edge: u32, bitrate: u32, fps: u32) -> String {
    match (max_edge, bitrate, fps) {
        (720, 1_500_000, 30) => "eco".into(),
        (1080, 4_000_000, 60) => "balanced".into(),
        (1440, 8_000_000, 60) => "hd".into(),
        _ => "custom".into(),
    }
}

fn normalize_stream_quality(
    preset: Option<&str>,
    max_edge: Option<u32>,
    bitrate: Option<u32>,
    fps: Option<u32>,
    fallback: &UserPrefs,
) -> (String, u32, u32, u32) {
    let (base_m, base_b, base_f) = preset.and_then(preset_quality_tuple).unwrap_or((
        fallback.max_edge,
        fallback.bitrate,
        fallback.fps,
    ));
    let m = max_edge
        .unwrap_or(base_m)
        .clamp(MIN_STREAM_MAX_EDGE, MAX_STREAM_MAX_EDGE);
    let b = bitrate
        .unwrap_or(base_b)
        .clamp(MIN_STREAM_BITRATE, MAX_STREAM_BITRATE);
    let f = fps.unwrap_or(base_f).clamp(MIN_STREAM_FPS, MAX_STREAM_FPS);
    (classify_quality_preset(m, b, f), m, b, f)
}

fn prefs_file_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    let dir = env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("droiddom"))
        .unwrap_or_else(|| env::temp_dir().join("droiddom"));
    #[cfg(not(target_os = "windows"))]
    let dir = env::temp_dir().join("droiddom");
    dir.join("prefs.json")
}

fn load_user_prefs_from(path: &Path) -> UserPrefs {
    let Ok(raw) = fs::read_to_string(path) else {
        return UserPrefs::default();
    };
    serde_json::from_str::<UserPrefs>(raw.trim())
        .map(UserPrefs::sanitized)
        .unwrap_or_default()
}

/// Reads existing JSON prefs from `path` (preserving any unknown fields and untouched keys from
/// sibling Live Deck windows), merges `patch` keys, sanitizes, and writes atomically.
fn update_and_persist_prefs_at(path: &Path, patch: &Value) -> Result<UserPrefs, String> {
    let mut merged_map = fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(raw.trim()).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    if let Some(patch_obj) = patch.as_object() {
        for (k, v) in patch_obj {
            merged_map.insert(k.clone(), v.clone());
        }
    }

    let merged_val = Value::Object(merged_map.clone());
    let clean = serde_json::from_value::<UserPrefs>(merged_val)
        .map(UserPrefs::sanitized)
        .unwrap_or_default();

    if let Ok(Value::Object(clean_map)) = serde_json::to_value(&clean) {
        for (k, v) in clean_map {
            merged_map.insert(k, v);
        }
    }

    let body =
        serde_json::to_string_pretty(&Value::Object(merged_map)).map_err(|e| e.to_string())?;
    atomic_write_file(path, body.as_bytes())?;
    set_owner_only_permissions(path);
    Ok(clean)
}

fn load_user_prefs() -> UserPrefs {
    load_user_prefs_from(&prefs_file_path())
}

fn update_and_persist_prefs(patch: &Value) -> Result<UserPrefs, String> {
    update_and_persist_prefs_at(&prefs_file_path(), patch)
}

fn push_log_entry(logs: &mut VecDeque<Value>, entry: Value) {
    while logs.len() >= MAX_HUB_LOGS {
        logs.pop_front();
    }
    logs.push_back(entry);
}

fn is_wireless_serial(serial: &str) -> bool {
    crate::adb_ops::is_wireless_serial(serial)
}

fn infer_transport(serial: &str) -> &'static str {
    if is_wireless_serial(serial) {
        "wifi"
    } else {
        "usb"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupPhase {
    Running,
    InProgress,
    Done,
}

fn is_same_physical_device(
    old_serial: &str,
    old_hw_serial: &str,
    new_serial: &str,
    new_hw_serial: &str,
) -> bool {
    old_serial == new_serial
        || (!old_hw_serial.is_empty()
            && !new_hw_serial.is_empty()
            && old_hw_serial == new_hw_serial)
}

/// Migrates active `user`/`handoff` control gates atomically across USB↔Wi-Fi transport aliases
/// of the same physical device (`hw_serial`), and only releases `user` lock when switching to a
/// genuinely different physical phone (`P1-6`).
fn migrate_or_reset_control_gate(
    old_serial: &str,
    old_hw_serial: &str,
    new_serial: &str,
    new_hw_serial: &str,
    current_ctrl: &ControlState,
    owner_pid: u32,
) -> ControlState {
    if old_serial == new_serial {
        return current_ctrl.clone();
    }
    if is_same_physical_device(old_serial, old_hw_serial, new_serial, new_hw_serial) {
        let mut preserved = current_ctrl.clone();
        if preserved.mode == "user" && preserved.owner_pid == 0 {
            preserved.owner_pid = owner_pid;
        }
        if preserved.mode == "user" || preserved.mode == "handoff" {
            // Write destination gate BEFORE deleting old gate so handoff/user lock is never dropped mid-migration
            persist_control_gate_state(new_serial, &preserved);
            let _ = fs::remove_file(control_gate_file(old_serial));
        }
        return preserved;
    }

    if current_ctrl.mode == "user" {
        persist_control_gate_state(old_serial, &ControlState::default_agent());
    }
    let mut next_ctrl = load_and_reconcile_persisted_gate(new_serial);
    if next_ctrl.mode == "user" {
        next_ctrl.owner_pid = owner_pid;
        persist_control_gate_state(new_serial, &next_ctrl);
    }
    next_ctrl
}

fn extract_wifi_target_from_message(msg: &str) -> Option<String> {
    let after = msg.split_once(" at ")?.1;
    let token = after.split_whitespace().next()?.trim();
    if token.contains(':') && validate_serial(token).is_ok() {
        Some(token.to_string())
    } else {
        None
    }
}

fn find_recovery_target(
    devices: &[AdbDeviceInfo],
    active_serial: &str,
    active_hw_serial: &str,
) -> Option<AdbDeviceInfo> {
    if let Some(exact) = devices
        .iter()
        .find(|d| d.serial == active_serial && d.state == "device")
    {
        return Some(exact.clone());
    }
    if !active_hw_serial.is_empty() {
        if let Some(wifi_match) = devices.iter().find(|d| {
            d.state == "device" && d.hw_serial == active_hw_serial && d.transport == "wifi"
        }) {
            return Some(wifi_match.clone());
        }
        if let Some(any_match) = devices
            .iter()
            .find(|d| d.state == "device" && d.hw_serial == active_hw_serial)
        {
            return Some(any_match.clone());
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlState {
    pub mode: String, // "agent" | "user" | "handoff"
    pub reason: String,
    #[serde(default)]
    pub since_epoch_ms: u64,
    #[serde(default)]
    pub owner_pid: u32,
}

impl ControlState {
    fn default_agent() -> Self {
        Self {
            mode: "agent".into(),
            reason: "Agent running · Touch screen to take over".into(),
            since_epoch_ms: 0,
            owner_pid: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EnsureDeckOutcome {
    pub port: u16,
    pub spawned_by_caller: bool,
    pub instance_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveDiscoveryRecord {
    port: u16,
    serial: String,
    pid: u32,
    instance_id: String,
    token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserDismissedRecord {
    #[serde(default)]
    owner_pid: u32,
    #[serde(default)]
    since_epoch_ms: u64,
}

#[derive(Debug, Clone)]
enum ClientQueueItem {
    Control(Vec<u8>),
    StreamConfig {
        stream_gen: u16,
        frame: Vec<u8>,
    },
    Video {
        stream_gen: u16,
        is_key: bool,
        frame: Arc<Vec<u8>>,
    },
}

struct ClientQueue {
    closed: bool,
    visible: bool,
    items: VecDeque<ClientQueueItem>,
    control_count: usize,
    video_count: usize,
    awaiting_keyframe: bool,
}

impl ClientQueue {
    fn new() -> Self {
        Self {
            closed: false,
            visible: true,
            items: VecDeque::with_capacity(24),
            control_count: 0,
            video_count: 0,
            awaiting_keyframe: false,
        }
    }

    fn push_control(&mut self, raw_frame: Vec<u8>) {
        if self.closed {
            return;
        }
        if self.control_count >= CLIENT_CONTROL_QUEUE_CAP
            && let Some(pos) = self
                .items
                .iter()
                .position(|it| matches!(it, ClientQueueItem::Control(_)))
        {
            self.items.remove(pos);
            self.control_count = self.control_count.saturating_sub(1);
        }
        self.items.push_back(ClientQueueItem::Control(raw_frame));
        self.control_count += 1;
    }

    /// Generation barrier: evicts any older-gen queued video/config frames BEFORE enqueuing
    /// the new `stream_config` so old-generation binaries can NEVER arrive after `stream_config` (`R2-P1-03`).
    fn push_stream_config(&mut self, stream_gen: u16, raw_frame: Vec<u8>) {
        if self.closed {
            return;
        }
        self.items.retain(|it| match it {
            ClientQueueItem::Video { stream_gen: g, .. } if *g < stream_gen => false,
            ClientQueueItem::StreamConfig { stream_gen: g, .. } if *g < stream_gen => false,
            _ => true,
        });
        self.recount();
        self.awaiting_keyframe = false;
        self.items.push_back(ClientQueueItem::StreamConfig {
            stream_gen,
            frame: raw_frame,
        });
    }

    fn push_video(&mut self, stream_gen: u16, is_key: bool, raw_frame: &Arc<Vec<u8>>) {
        if self.closed || !self.visible {
            return;
        }
        if self.awaiting_keyframe && !is_key {
            return;
        }
        if self.video_count >= CLIENT_VIDEO_QUEUE_CAP {
            if is_key {
                self.items
                    .retain(|it| !matches!(it, ClientQueueItem::Video { .. }));
                self.recount();
            } else {
                self.items
                    .retain(|it| !matches!(it, ClientQueueItem::Video { is_key: false, .. }));
                self.recount();
                self.awaiting_keyframe = true;
                return;
            }
        }
        if is_key {
            self.awaiting_keyframe = false;
        }
        self.items.push_back(ClientQueueItem::Video {
            stream_gen,
            is_key,
            frame: Arc::clone(raw_frame),
        });
        self.video_count += 1;
    }

    fn set_visible(&mut self, visible: bool) -> bool {
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        if !visible {
            self.items
                .retain(|it| !matches!(it, ClientQueueItem::Video { .. }));
            self.recount();
            self.awaiting_keyframe = true;
        } else {
            self.awaiting_keyframe = true;
        }
        true
    }

    fn pop_next(&mut self) -> Option<Vec<u8>> {
        let item = self.items.pop_front()?;
        match item {
            ClientQueueItem::Control(b) => {
                self.control_count = self.control_count.saturating_sub(1);
                Some(b)
            }
            ClientQueueItem::StreamConfig { frame, .. } => Some(frame),
            ClientQueueItem::Video { frame, .. } => {
                self.video_count = self.video_count.saturating_sub(1);
                Some((*frame).clone())
            }
        }
    }

    fn recount(&mut self) {
        let mut c = 0usize;
        let mut v = 0usize;
        for it in &self.items {
            match it {
                ClientQueueItem::Control(_) => c += 1,
                ClientQueueItem::Video { .. } => v += 1,
                ClientQueueItem::StreamConfig { .. } => {}
            }
        }
        self.control_count = c;
        self.video_count = v;
    }
}

struct WsClientHandle {
    id: u64,
    queue: Mutex<ClientQueue>,
    cv: Condvar,
    stream_shutdown: TcpStream,
}

impl WsClientHandle {
    fn push_control(&self, raw_frame: Vec<u8>) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_control(raw_frame);
            self.cv.notify_one();
        }
    }

    fn push_stream_config(&self, stream_gen: u16, raw_frame: Vec<u8>) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_stream_config(stream_gen, raw_frame);
            self.cv.notify_one();
        }
    }

    fn push_video(&self, stream_gen: u16, is_key: bool, raw_frame: &Arc<Vec<u8>>) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_video(stream_gen, is_key, raw_frame);
            self.cv.notify_one();
        }
    }

    fn set_visible(&self, visible: bool) -> bool {
        if let Ok(mut q) = self.queue.lock() {
            let changed = q.set_visible(visible);
            if changed {
                self.cv.notify_one();
            }
            changed
        } else {
            false
        }
    }

    fn is_visible(&self) -> bool {
        self.queue
            .lock()
            .map(|q| !q.closed && q.visible)
            .unwrap_or(false)
    }

    fn close(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.closed = true;
            self.cv.notify_all();
        }
        let _ = self.stream_shutdown.shutdown(Shutdown::Both);
    }
}

/// Single authoritative lock coordinating active WS viewers, upstream video pump epoch,
/// visibility pausing, and atomic `(latest_config, bounded_contiguous_gop)` late-join cache (`R2-P1-03`/`04`/`05`).
struct StreamCoordinator {
    clients: Vec<Arc<WsClientHandle>>,
    pump_running: bool,
    pump_epoch: u64,
    paused_for_visibility: bool,
    upstream_writer: Option<TcpStream>,
    latest_stream_init: Option<(u16, String)>,
    latest_gop: VecDeque<(bool, Arc<Vec<u8>>)>,
    gop_complete: bool,
}

impl StreamCoordinator {
    fn new() -> Self {
        Self {
            clients: Vec::new(),
            pump_running: false,
            pump_epoch: 0,
            paused_for_visibility: false,
            upstream_writer: None,
            latest_stream_init: None,
            latest_gop: VecDeque::with_capacity(MAX_CACHED_GOP_FRAMES),
            gop_complete: false,
        }
    }

    fn visible_client_count(&self) -> usize {
        self.clients.iter().filter(|c| c.is_visible()).count()
    }

    fn reset_gop_cache(&mut self) {
        self.latest_stream_init = None;
        self.latest_gop.clear();
        self.gop_complete = false;
    }

    fn hydrate_client(&self, client: &WsClientHandle) -> bool {
        if let Some((stream_gen, init_json)) = &self.latest_stream_init {
            client.push_stream_config(*stream_gen, encode_ws_frame(0x81, init_json.as_bytes()));
            if self.gop_complete && !self.latest_gop.is_empty() {
                for (is_key, frame) in &self.latest_gop {
                    client.push_video(*stream_gen, *is_key, frame);
                }
                return true;
            }
            return false;
        }
        false
    }

    fn send_idr_request(&self) {
        if let Some(ref sock) = self.upstream_writer
            && let Ok(mut w) = sock.try_clone()
        {
            let _ = w.write_all(b"R").and_then(|_| w.flush());
        }
    }

    fn stop_upstream_socket(&mut self) {
        if let Some(sock) = self.upstream_writer.take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }
}

struct LiveHub {
    serial: RwLock<String>,
    active_hw_serial: RwLock<String>,
    active_model: RwLock<String>,
    active_rom: RwLock<String>,
    active_android_version: RwLock<String>,
    conn_state: RwLock<String>, // "connected" | "reconnecting" | "waiting_for_device"
    session_epoch: AtomicU64,
    screen_power_off: AtomicBool,
    logs: Mutex<VecDeque<Value>>,
    prefs: Mutex<UserPrefs>,
    device_switch_lock: Mutex<()>,
    cleanup_state: (Mutex<CleanupPhase>, Condvar),
    privilege: PrivilegeMode,
    port: u16,
    instance_id: String,
    token: String,
    owner_parent_pid: Option<u32>,
    video_fwd_port: Mutex<u16>,
    control: Mutex<ControlState>,
    viewport: Mutex<(u32, u32, i32)>,
    input_lock: Mutex<()>,
    xray_state: Mutex<Option<(u64, PersistedSessionState)>>,
    next_xray_scan_id: AtomicU64,
    stream: Mutex<StreamCoordinator>,
    next_client_id: AtomicU64,
    active_conns: AtomicUsize,
    shutdown_flag: AtomicBool,
    overlay_proxy:
        Arc<Mutex<Option<tao::event_loop::EventLoopProxy<crate::overlay_win::OverlayCmd>>>>,
}

enum SwitchDeviceError {
    OwnedByOther {
        owner_port: u16,
        owner_serial: String,
    },
    Failed(String),
}

impl LiveHub {
    fn active_serial(&self) -> String {
        self.serial.read().unwrap().clone()
    }

    fn active_hw_serial(&self) -> String {
        self.active_hw_serial.read().unwrap().clone()
    }

    fn active_model(&self) -> String {
        self.active_model.read().unwrap().clone()
    }

    fn active_rom(&self) -> String {
        self.active_rom.read().unwrap().clone()
    }

    fn active_android_version(&self) -> String {
        self.active_android_version.read().unwrap().clone()
    }

    fn current_conn_state(&self) -> String {
        self.conn_state.read().unwrap().clone()
    }

    fn current_session_epoch(&self) -> u64 {
        self.session_epoch.load(Ordering::SeqCst)
    }

    fn bump_session_epoch(&self) -> u64 {
        self.session_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn set_conn_state(&self, next: &str) -> bool {
        let mut guard = self.conn_state.write().unwrap();
        if *guard == next {
            return false;
        }
        *guard = next.to_string();
        true
    }

    fn apply_device_identity(
        &self,
        new_serial: &str,
        hw_serial: &str,
        model: &str,
        rom: &str,
        android_version: &str,
    ) -> String {
        let old_serial = {
            let mut s = self.serial.write().unwrap();
            std::mem::replace(&mut *s, new_serial.to_string())
        };
        if !hw_serial.is_empty() || old_serial != new_serial {
            *self.active_hw_serial.write().unwrap() = hw_serial.to_string();
        }
        if !model.is_empty() {
            *self.active_model.write().unwrap() = model.to_string();
        }
        if !rom.is_empty() {
            *self.active_rom.write().unwrap() = rom.to_string();
        }
        if !android_version.is_empty() || old_serial != new_serial {
            *self.active_android_version.write().unwrap() = android_version.to_string();
        }
        old_serial
    }

    fn push_log(&self, level: &str, msg: impl Into<String>) {
        let serial = self.active_serial();
        let entry = json!({
            "type": "log",
            "ts": now_epoch_ms(),
            "level": level,
            "msg": msg.into(),
            "serial": serial,
        });
        {
            let mut logs = self.logs.lock().unwrap();
            push_log_entry(&mut logs, entry.clone());
        }
        self.broadcast_text(&entry.to_string());
    }

    fn update_discovery_for_serial_switch(&self, old_serial: &str, new_serial: &str) {
        if old_serial != new_serial {
            remove_discovery_if_owned(old_serial, &self.instance_id);
        }
        let rec = LiveDiscoveryRecord {
            port: self.port,
            serial: new_serial.to_string(),
            pid: std::process::id(),
            instance_id: self.instance_id.clone(),
            token: self.token.clone(),
        };
        let _ = write_discovery_record(&rec);
    }

    fn build_devices_payload(&self, devices: &[AdbDeviceInfo], msg_type: Option<&str>) -> Value {
        let active_serial = self.active_serial();
        let active_hw_serial = self.active_hw_serial();
        let conn_state = self.current_conn_state();
        let session_epoch = self.current_session_epoch();
        let items: Vec<Value> = devices
            .iter()
            .map(|d| {
                let is_active = d.serial == active_serial;
                let (has_live_deck, live_port, owned_by_other) = if is_active {
                    (true, Some(self.port), false)
                } else if let Some(rec) = read_discovery_record(&d.serial) {
                    let other = !ct_eq(&rec.instance_id, &self.instance_id);
                    (true, Some(rec.port), other)
                } else if !d.hw_serial.is_empty()
                    && d.hw_serial != active_hw_serial
                    && let Some(rec) =
                        find_other_live_deck_owner(&d.serial, &d.hw_serial, &self.instance_id)
                {
                    (true, Some(rec.port), true)
                } else {
                    (false, None, false)
                };
                let transport = if d.transport.is_empty() {
                    infer_transport(&d.serial).to_string()
                } else {
                    d.transport.clone()
                };
                json!({
                    "serial": d.serial,
                    "state": d.state,
                    "transport": transport,
                    "model": d.model,
                    "product": d.product,
                    "androidVersion": d.android_version,
                    "hwSerial": d.hw_serial,
                    "hasLiveDeck": has_live_deck,
                    "ownedByOther": owned_by_other,
                    "livePort": live_port,
                    "isActive": is_active,
                })
            })
            .collect();
        let mut obj = json!({
            "ok": true,
            "activeSerial": active_serial,
            "activeHwSerial": active_hw_serial,
            "connState": conn_state,
            "sessionEpoch": session_epoch,
            "devices": items,
        });
        if let Some(t) = msg_type
            && let Some(m) = obj.as_object_mut()
        {
            m.insert("type".into(), json!(t));
        }
        obj
    }

    fn broadcast_devices_update(&self, devices: &[AdbDeviceInfo]) {
        let payload = self.build_devices_payload(devices, Some("devices_update"));
        self.broadcast_text(&payload.to_string());
    }

    fn stop_video_pump_cleanly(&self) {
        let mut st = self.stream.lock().unwrap();
        st.pump_epoch = st.pump_epoch.wrapping_add(1);
        st.pump_running = false;
        st.stop_upstream_socket();
        st.reset_gop_cache();
    }

    fn restart_video_pump_if_visible(self: &Arc<Self>) {
        if self.shutdown_flag.load(Ordering::SeqCst) || self.current_conn_state() != "connected" {
            return;
        }
        let spawn_epoch = {
            let mut st = self.stream.lock().unwrap();
            if st.visible_client_count() == 0 {
                st.paused_for_visibility = true;
                st.stop_upstream_socket();
                st.pump_running = false;
                None
            } else {
                st.paused_for_visibility = false;
                st.stop_upstream_socket();
                st.reset_gop_cache();
                st.pump_running = true;
                st.pump_epoch = st.pump_epoch.wrapping_add(1);
                Some(st.pump_epoch)
            }
        };
        if let Some(epoch) = spawn_epoch {
            spawn_shared_video_pump(self, epoch);
        }
    }

    fn enter_waiting_for_device(
        &self,
        failed_serial: &str,
        expected_session_epoch: u64,
        reason_code: &str,
        reason: &str,
    ) {
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return;
        }
        if self.current_session_epoch() != expected_session_epoch
            || self.active_serial() != failed_serial
        {
            return;
        }
        invalidate_device_caches(failed_serial);
        *self.video_fwd_port.lock().unwrap() = 0;
        self.stop_video_pump_cleanly();
        let transitioned = self.set_conn_state("waiting_for_device");
        if transitioned {
            let user_msg = match reason_code {
                "unauthorized" => {
                    "Device unauthorized — accept the USB debugging prompt on phone".to_string()
                }
                "offline" => {
                    "Device offline — replug USB cable or toggle USB debugging".to_string()
                }
                _ => format!(
                    "Device {} unplugged — waiting to reconnect...",
                    failed_serial
                ),
            };
            self.push_log(
                "warn",
                format!(
                    "Device {} {} ({}) — waiting to reconnect...",
                    failed_serial, reason_code, reason
                ),
            );
            let msg = json!({
                "type": "connection_state",
                "state": "waiting_for_device",
                "reasonCode": reason_code,
                "serial": failed_serial,
                "sessionEpoch": self.current_session_epoch(),
                "message": user_msg
            })
            .to_string();
            self.broadcast_text(&msg);
        }
    }

    fn attempt_hotplug_reconnect(self: &Arc<Self>, target: &AdbDeviceInfo) -> bool {
        let _switch_guard = self.device_switch_lock.lock().unwrap();
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return false;
        }
        if self.current_conn_state() != "waiting_for_device" {
            return false;
        }
        let old_serial = self.active_serial();
        let old_hw_serial = self.active_hw_serial();
        let new_serial = target.serial.clone();

        if new_serial != old_serial
            && find_other_live_deck_owner(&new_serial, "", &self.instance_id).is_some()
        {
            return false;
        }

        self.set_conn_state("reconnecting");
        self.broadcast_text(
            &json!({
                "type": "connection_state",
                "state": "reconnecting",
                "serial": new_serial,
                "sessionEpoch": self.current_session_epoch(),
                "message": if new_serial != old_serial {
                    format!("Switching to {} ({})…", new_serial, target.transport)
                } else {
                    format!("Reconnecting to {}…", new_serial)
                }
            })
            .to_string(),
        );
        if new_serial != old_serial {
            self.push_log(
                "info",
                format!(
                    "Detected same physical device on {} ({}) — seamlessly reconnecting...",
                    new_serial, target.transport
                ),
            );
        } else {
            self.push_log(
                "info",
                format!(
                    "Device {} back online — reconnecting daemon & stream...",
                    new_serial
                ),
            );
        }

        invalidate_device_caches(&new_serial);
        let mut client = match DaemonClient::connect_or_spawn(Some(&new_serial), self.privilege) {
            Ok(c) => c,
            Err(e) => {
                self.set_conn_state("waiting_for_device");
                self.push_log(
                    "warn",
                    format!("Reconnect daemon failed for {}: {}", new_serial, e),
                );
                self.broadcast_text(
                    &json!({
                        "type": "connection_state",
                        "state": "waiting_for_device",
                        "reasonCode": "offline",
                        "serial": old_serial,
                        "sessionEpoch": self.current_session_epoch(),
                        "message": "Device disconnected — waiting to reconnect..."
                    })
                    .to_string(),
                );
                return false;
            }
        };

        let prefs = self.prefs.lock().unwrap().clone();
        let _ = client.request(&format!(
            "stream_config\t{}\t{}\t{}",
            prefs.max_edge, prefs.bitrate, prefs.fps
        ));

        let new_fwd_port = match ensure_video_forward_port(&new_serial) {
            Ok(p) => p,
            Err(e) => {
                self.set_conn_state("waiting_for_device");
                self.push_log(
                    "warn",
                    format!("Video port forward failed for {}: {}", new_serial, e),
                );
                return false;
            }
        };

        let info_v: Value = client
            .request("info")
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({}));

        let model = info_v
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                if !target.model.is_empty() {
                    target.model.clone()
                } else {
                    self.active_model()
                }
            });
        let rom = info_v
            .get("rom")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
            .to_string();
        let android_version = info_v
            .get("androidVersion")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| target.android_version.clone());
        let hw_serial = if !target.hw_serial.is_empty() {
            target.hw_serial.clone()
        } else {
            old_hw_serial.clone()
        };
        let (fallback_w, fallback_h, fallback_rot) = *self.viewport.lock().unwrap();
        let w = info_v
            .get("screenW")
            .and_then(|v| v.as_u64())
            .unwrap_or(fallback_w as u64) as u32;
        let h = info_v
            .get("screenH")
            .and_then(|v| v.as_u64())
            .unwrap_or(fallback_h as u64) as u32;
        let rot = info_v
            .get("rotation")
            .and_then(|v| v.as_i64())
            .unwrap_or(fallback_rot as i64) as i32;
        let screen_off = info_v
            .get("screenPowerOff")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let migrated_ctrl = {
            let mut ctrl = self.control.lock().unwrap();
            let next_ctrl = migrate_or_reset_control_gate(
                &old_serial,
                &old_hw_serial,
                &new_serial,
                &hw_serial,
                &ctrl,
                std::process::id(),
            );
            *ctrl = next_ctrl.clone();
            next_ctrl
        };

        let new_session_epoch = self.bump_session_epoch();
        self.apply_device_identity(&new_serial, &hw_serial, &model, &rom, &android_version);
        *self.video_fwd_port.lock().unwrap() = new_fwd_port;
        self.screen_power_off.store(screen_off, Ordering::SeqCst);
        *self.xray_state.lock().unwrap() = None;
        self.update_discovery_for_serial_switch(&old_serial, &new_serial);
        self.update_viewport_and_notify_overlay(w.max(1), h.max(1), rot);
        self.set_conn_state("connected");

        let transport = if target.transport.is_empty() {
            infer_transport(&new_serial).to_string()
        } else {
            target.transport.clone()
        };

        self.broadcast_text(
            &json!({
                "type": "device_reconnected",
                "serial": new_serial,
                "model": model,
                "rom": rom,
                "androidVersion": android_version,
                "transport": transport,
                "hwSerial": hw_serial,
                "sessionEpoch": new_session_epoch,
                "screenW": w.max(1),
                "screenH": h.max(1),
                "rotation": rot,
                "screenPowerOff": screen_off
            })
            .to_string(),
        );
        self.broadcast_text(
            &json!({
                "type": "control_state",
                "mode": migrated_ctrl.mode,
                "reason": migrated_ctrl.reason,
                "since_epoch_ms": migrated_ctrl.since_epoch_ms
            })
            .to_string(),
        );
        self.broadcast_text(
            &json!({
                "type": "display_power",
                "off": screen_off
            })
            .to_string(),
        );
        self.push_log(
            "info",
            format!("Reconnected to {} ({} · {})", new_serial, model, transport),
        );

        self.restart_video_pump_if_visible();
        true
    }

    fn switch_active_device(
        self: &Arc<Self>,
        target_serial: &str,
    ) -> Result<Value, SwitchDeviceError> {
        validate_serial(target_serial).map_err(SwitchDeviceError::Failed)?;
        let _switch_guard = self.device_switch_lock.lock().unwrap();
        let old_serial = self.active_serial();
        let old_hw_serial = self.active_hw_serial();

        let devices_list = list_adb_devices_detailed(true).unwrap_or_default();
        let dev_entry = devices_list.iter().find(|d| d.serial == target_serial);
        let target_hw_serial = dev_entry.map(|d| d.hw_serial.clone()).unwrap_or_default();
        let same_physical = is_same_physical_device(
            &old_serial,
            &old_hw_serial,
            target_serial,
            &target_hw_serial,
        );

        // Enforce per-physical-device hub ownership: never steal a device already owned by another Live Deck (`P1-4`)
        if !same_physical
            && let Some(owner) =
                find_other_live_deck_owner(target_serial, &target_hw_serial, &self.instance_id)
        {
            return Err(SwitchDeviceError::OwnedByOther {
                owner_port: owner.port,
                owner_serial: owner.serial,
            });
        }
        if old_serial != target_serial
            && let Some(owner) = find_other_live_deck_owner(target_serial, "", &self.instance_id)
        {
            return Err(SwitchDeviceError::OwnedByOther {
                owner_port: owner.port,
                owner_serial: owner.serial,
            });
        }

        // Only restore physical screen power when switching to a genuinely DIFFERENT phone (`P1-1`/`P1-6`)
        if !same_physical
            && self.screen_power_off.load(Ordering::SeqCst)
            && let Ok(mut old_client) =
                DaemonClient::connect_or_spawn(Some(&old_serial), self.privilege)
            && let Ok(ack) = old_client.request_with_timeout("screen_power\ton", 2000)
            && check_agent_ok(&ack).is_ok()
        {
            self.screen_power_off.store(false, Ordering::SeqCst);
        }

        self.stop_video_pump_cleanly();
        *self.xray_state.lock().unwrap() = None;
        let switching_epoch = self.bump_session_epoch();
        self.set_conn_state("reconnecting");
        self.broadcast_text(
            &json!({
                "type": "connection_state",
                "state": "reconnecting",
                "serial": target_serial,
                "sessionEpoch": switching_epoch,
                "message": format!("Switching to {}…", target_serial)
            })
            .to_string(),
        );

        let mut client = match DaemonClient::connect_or_spawn(Some(target_serial), self.privilege) {
            Ok(c) => c,
            Err(e) => {
                let reverted_epoch = self.bump_session_epoch();
                self.set_conn_state("connected");
                self.broadcast_text(
                    &json!({
                        "type": "connection_state",
                        "state": "connected",
                        "serial": old_serial,
                        "sessionEpoch": reverted_epoch,
                        "message": ""
                    })
                    .to_string(),
                );
                self.restart_video_pump_if_visible();
                self.push_log(
                    "error",
                    format!("Failed switching to {}: {}", target_serial, e),
                );
                return Err(SwitchDeviceError::Failed(e));
            }
        };

        let prefs = self.prefs.lock().unwrap().clone();
        let _ = client.request(&format!(
            "stream_config\t{}\t{}\t{}",
            prefs.max_edge, prefs.bitrate, prefs.fps
        ));

        let new_fwd_port = match ensure_video_forward_port(target_serial) {
            Ok(p) => p,
            Err(e) => {
                let reverted_epoch = self.bump_session_epoch();
                self.set_conn_state("connected");
                self.broadcast_text(
                    &json!({
                        "type": "connection_state",
                        "state": "connected",
                        "serial": old_serial,
                        "sessionEpoch": reverted_epoch,
                        "message": ""
                    })
                    .to_string(),
                );
                self.restart_video_pump_if_visible();
                self.push_log(
                    "error",
                    format!("Failed forwarding video for {}: {}", target_serial, e),
                );
                return Err(SwitchDeviceError::Failed(e));
            }
        };

        let info_v: Value = client
            .request("info")
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({}));

        let model = info_v
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| dev_entry.map(|d| d.model.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "Android".to_string());
        let rom = info_v
            .get("rom")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
            .to_string();
        let android_version = info_v
            .get("androidVersion")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                dev_entry
                    .map(|d| d.android_version.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        let hw_serial = if !target_hw_serial.is_empty() {
            target_hw_serial
        } else if same_physical {
            old_hw_serial.clone()
        } else {
            String::new()
        };
        let transport = dev_entry
            .map(|d| d.transport.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| infer_transport(target_serial).to_string());
        let w = info_v
            .get("screenW")
            .and_then(|v| v.as_u64())
            .unwrap_or(1080) as u32;
        let h = info_v
            .get("screenH")
            .and_then(|v| v.as_u64())
            .unwrap_or(2400) as u32;
        let rot = info_v.get("rotation").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let screen_off = info_v
            .get("screenPowerOff")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let migrated_ctrl = {
            let mut ctrl = self.control.lock().unwrap();
            let next_ctrl = migrate_or_reset_control_gate(
                &old_serial,
                &old_hw_serial,
                target_serial,
                &hw_serial,
                &ctrl,
                std::process::id(),
            );
            *ctrl = next_ctrl.clone();
            next_ctrl
        };

        let final_epoch = self.bump_session_epoch();
        self.apply_device_identity(target_serial, &hw_serial, &model, &rom, &android_version);
        *self.video_fwd_port.lock().unwrap() = new_fwd_port;
        self.screen_power_off.store(screen_off, Ordering::SeqCst);
        self.update_discovery_for_serial_switch(&old_serial, target_serial);
        self.update_viewport_and_notify_overlay(w.max(1), h.max(1), rot);
        self.set_conn_state("connected");

        let info_msg = json!({
            "type": "device_info",
            "serial": target_serial,
            "model": model,
            "rom": rom,
            "androidVersion": android_version,
            "transport": transport,
            "hwSerial": hw_serial,
            "sessionEpoch": final_epoch,
            "screenW": w.max(1),
            "screenH": h.max(1),
            "rotation": rot,
            "screenPowerOff": screen_off,
            "connState": "connected"
        });
        self.broadcast_text(&info_msg.to_string());
        self.broadcast_text(
            &json!({
                "type": "display_power",
                "off": screen_off
            })
            .to_string(),
        );
        self.broadcast_text(
            &json!({
                "type": "connection_state",
                "state": "connected",
                "serial": target_serial,
                "sessionEpoch": final_epoch,
                "message": ""
            })
            .to_string(),
        );
        self.broadcast_text(
            &json!({
                "type": "control_state",
                "mode": migrated_ctrl.mode,
                "reason": migrated_ctrl.reason,
                "since_epoch_ms": migrated_ctrl.since_epoch_ms
            })
            .to_string(),
        );
        if !devices_list.is_empty() {
            self.broadcast_devices_update(&devices_list);
        }

        self.push_log(
            "info",
            format!(
                "Switched active device to {} ({} · {})",
                target_serial, model, transport
            ),
        );
        self.restart_video_pump_if_visible();

        Ok(json!({
            "ok": true,
            "serial": target_serial,
            "model": model,
            "rom": rom,
            "androidVersion": android_version,
            "transport": transport,
            "hwSerial": hw_serial,
            "sessionEpoch": final_epoch,
            "screenW": w.max(1),
            "screenH": h.max(1),
            "rotation": rot,
            "screenPowerOff": screen_off
        }))
    }

    fn broadcast_text(&self, payload: &str) {
        let frame = encode_ws_frame(0x81, payload.as_bytes());
        let clients: Vec<Arc<WsClientHandle>> = {
            let guard = self.stream.lock().unwrap();
            guard.clients.clone()
        };
        for c in clients {
            c.push_control(frame.clone());
        }
    }

    fn register_ws_client(self: &Arc<Self>, client: Arc<WsClientHandle>) {
        let connected = self.current_conn_state() == "connected";
        let spawn_epoch = {
            let mut st = self.stream.lock().unwrap();
            st.clients.push(Arc::clone(&client));
            st.paused_for_visibility = false;
            if !connected {
                None
            } else if st.pump_running {
                let hydrated_full_gop = st.hydrate_client(&client);
                if !hydrated_full_gop {
                    st.send_idr_request();
                }
                None
            } else {
                st.pump_running = true;
                st.pump_epoch = st.pump_epoch.wrapping_add(1);
                st.reset_gop_cache();
                Some(st.pump_epoch)
            }
        };
        if let Some(epoch) = spawn_epoch {
            spawn_shared_video_pump(self, epoch);
        }
    }

    fn remove_ws_client(&self, id: u64) {
        let mut st = self.stream.lock().unwrap();
        st.clients.retain(|c| c.id != id);
        if st.visible_client_count() == 0 {
            st.paused_for_visibility = true;
            st.stop_upstream_socket();
        }
    }

    fn set_client_visibility(self: &Arc<Self>, id: u64, visible: bool) {
        let connected = self.current_conn_state() == "connected";
        let spawn_epoch = {
            let mut st = self.stream.lock().unwrap();
            let Some(client) = st.clients.iter().find(|c| c.id == id).cloned() else {
                return;
            };
            client.set_visible(visible);
            let vis_count = st.visible_client_count();
            if vis_count == 0 {
                // True 0% Android encode + 0% desktop decode while all viewers are minimized/hidden (`R2-P1-05`)
                st.paused_for_visibility = true;
                st.stop_upstream_socket();
                None
            } else if visible && connected {
                st.paused_for_visibility = false;
                if st.pump_running {
                    let hydrated_full_gop = st.hydrate_client(&client);
                    if !hydrated_full_gop {
                        st.send_idr_request();
                    }
                    None
                } else {
                    st.pump_running = true;
                    st.pump_epoch = st.pump_epoch.wrapping_add(1);
                    st.reset_gop_cache();
                    Some(st.pump_epoch)
                }
            } else {
                None
            }
        };
        if let Some(epoch) = spawn_epoch {
            spawn_shared_video_pump(self, epoch);
        }
    }

    fn request_upstream_idr(self: &Arc<Self>) {
        if self.current_conn_state() != "connected" {
            return;
        }
        let spawn_epoch = {
            let mut st = self.stream.lock().unwrap();
            if st.pump_running {
                st.send_idr_request();
                None
            } else if st.visible_client_count() > 0 && !self.shutdown_flag.load(Ordering::SeqCst) {
                st.paused_for_visibility = false;
                st.pump_running = true;
                st.pump_epoch = st.pump_epoch.wrapping_add(1);
                st.reset_gop_cache();
                Some(st.pump_epoch)
            } else {
                None
            }
        };
        if let Some(epoch) = spawn_epoch {
            spawn_shared_video_pump(self, epoch);
        }
    }

    fn update_viewport_and_notify_overlay(&self, phys_w: u32, phys_h: u32, rotation: i32) {
        if phys_w == 0 || phys_h == 0 {
            return;
        }
        let changed = {
            let mut vp = self.viewport.lock().unwrap();
            if *vp != (phys_w, phys_h, rotation) {
                *vp = (phys_w, phys_h, rotation);
                true
            } else {
                false
            }
        };
        if changed {
            // Invalidate server-side X-Ray cache on ANY geometry or rotation change (incl. 180° flips) (`R2-P1-06`)
            *self.xray_state.lock().unwrap() = None;
            if let Ok(guard) = self.overlay_proxy.lock()
                && let Some(proxy) = guard.as_ref()
            {
                let _ = proxy.send_event(crate::overlay_win::OverlayCmd::SetViewport {
                    phys_w,
                    phys_h,
                    rotation,
                });
            }
        }
    }

    /// Serialized shutdown barrier (`P1-2`): guarantees exactly ONE caller runs physical display
    /// restore, control-gate release, discovery cleanup, and socket teardown, while any concurrent
    /// caller (Tao `on_close`, `/api/shutdown`, watchdog) waits until cleanup completes before exiting!
    fn graceful_shutdown(&self, user_initiated_close: bool) {
        {
            let (lock, cvar) = &self.cleanup_state;
            let mut phase = lock.lock().unwrap();
            match *phase {
                CleanupPhase::Done => return,
                CleanupPhase::InProgress => {
                    while *phase != CleanupPhase::Done {
                        phase = cvar.wait(phase).unwrap();
                    }
                    return;
                }
                CleanupPhase::Running => {
                    *phase = CleanupPhase::InProgress;
                }
            }
        }

        self.shutdown_flag.store(true, Ordering::SeqCst);
        let serial = self.active_serial();
        if self.screen_power_off.load(Ordering::SeqCst)
            && let Ok(mut client) = DaemonClient::connect_or_spawn(Some(&serial), self.privilege)
            && let Ok(ack) = client.request_with_timeout("screen_power\ton", 2500)
            && check_agent_ok(&ack).is_ok()
        {
            self.screen_power_off.store(false, Ordering::SeqCst);
        }
        let handoff_reason_if_active: Option<String> = {
            let mut ctrl = self.control.lock().unwrap();
            if ctrl.mode == "user" {
                *ctrl = ControlState::default_agent();
                persist_control_gate_state(&serial, &ctrl);
                None
            } else if ctrl.mode == "handoff" {
                Some(ctrl.reason.clone())
            } else {
                None
            }
        };
        if let Some(reason) = handoff_reason_if_active {
            // Ensure human is still notified on-device if desktop mirror closes during handoff (`R2-P1-11`)
            let _ = crate::adb_ops::post_android_handoff_notification(&serial, &reason);
        }
        if user_initiated_close {
            mark_user_dismissed_with_owner(&serial, self.owner_parent_pid.unwrap_or(0));
        }
        remove_discovery_if_owned(&serial, &self.instance_id);
        let clients_to_close = {
            let mut st = self.stream.lock().unwrap();
            st.stop_upstream_socket();
            std::mem::take(&mut st.clients)
        };
        for c in clients_to_close {
            c.close();
        }
        // Unblock listener.incoming() cleanly
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(120),
        );

        let (lock, cvar) = &self.cleanup_state;
        *lock.lock().unwrap() = CleanupPhase::Done;
        cvar.notify_all();
    }
}

fn spawn_device_watcher_thread(hub: Arc<LiveHub>) {
    thread::spawn(move || {
        let mut last_fingerprint = String::new();
        while !hub.shutdown_flag.load(Ordering::SeqCst) {
            let polled_epoch = hub.current_session_epoch();
            if let Ok(devices) = list_adb_devices_detailed(true) {
                // Skip stale poll snapshot if device switched while `adb devices -l` was running (`P1-5`)
                if hub.current_session_epoch() != polled_epoch {
                    continue;
                }
                let active_serial = hub.active_serial();
                // Populate hw_serial / android_version if still empty on initial attach
                if let Some(cur_dev) = devices.iter().find(|d| d.serial == active_serial) {
                    if !cur_dev.hw_serial.is_empty() && hub.active_hw_serial().is_empty() {
                        *hub.active_hw_serial.write().unwrap() = cur_dev.hw_serial.clone();
                    }
                    if !cur_dev.android_version.is_empty()
                        && hub.active_android_version().is_empty()
                    {
                        *hub.active_android_version.write().unwrap() =
                            cur_dev.android_version.clone();
                    }
                }

                let active_hw_serial = hub.active_hw_serial();
                let conn_state = hub.current_conn_state();

                if conn_state == "connected" {
                    let active_dev = devices.iter().find(|d| d.serial == active_serial);
                    let is_online = active_dev.is_some_and(|d| d.state == "device");
                    if !is_online {
                        let (reason_code, reason_detail) =
                            match active_dev.map(|d| d.state.as_str()) {
                                Some("unauthorized") => (
                                    "unauthorized",
                                    "ADB device unauthorized (accept phone prompt)",
                                ),
                                Some("offline") => ("offline", "ADB device offline"),
                                Some(other) => ("offline", other),
                                None => ("unplugged", "ADB device missing/unplugged"),
                            };
                        hub.enter_waiting_for_device(
                            &active_serial,
                            polled_epoch,
                            reason_code,
                            reason_detail,
                        );
                        if let Some(target) =
                            find_recovery_target(&devices, &active_serial, &active_hw_serial)
                        {
                            hub.attempt_hotplug_reconnect(&target);
                        }
                    }
                } else if conn_state == "waiting_for_device"
                    && let Some(target) =
                        find_recovery_target(&devices, &active_serial, &active_hw_serial)
                {
                    hub.attempt_hotplug_reconnect(&target);
                }

                let fp = compute_devices_fingerprint(&hub, &devices);
                if fp != last_fingerprint {
                    last_fingerprint = fp;
                    hub.broadcast_devices_update(&devices);
                }
            }

            let wait_ms = if hub.current_conn_state() != "connected" {
                1000
            } else {
                2500
            };
            let mut slept = 0u64;
            while slept < wait_ms && !hub.shutdown_flag.load(Ordering::SeqCst) {
                let step = (wait_ms - slept).min(200);
                thread::sleep(Duration::from_millis(step));
                slept += step;
            }
        }
    });
}

fn compute_devices_fingerprint(hub: &LiveHub, devices: &[AdbDeviceInfo]) -> String {
    let active_serial = hub.active_serial();
    let conn_state = hub.current_conn_state();
    let mut fp = format!(
        "{}|{}|{}|",
        active_serial,
        conn_state,
        hub.current_session_epoch()
    );
    for d in devices {
        let has_deck = d.serial == active_serial || read_discovery_record(&d.serial).is_some();
        fp.push_str(&format!(
            "{}:{}:{}:{}:{}:{};",
            d.serial, d.state, d.transport, d.model, d.android_version, has_deck
        ));
    }
    fp
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(target_os = "windows")]
fn fill_os_random(buf: &mut [u8]) -> bool {
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: isize,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    let status = unsafe {
        BCryptGenRandom(
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status == 0
}

#[cfg(unix)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .is_ok()
}

#[cfg(not(any(target_os = "windows", unix)))]
fn fill_os_random(_buf: &mut [u8]) -> bool {
    false
}

fn generate_random_hex_128() -> String {
    let mut bytes = [0u8; 16];
    if !fill_os_random(&mut bytes) {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        for chunk in bytes.chunks_mut(8) {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(now_epoch_ms());
            h.write_u32(std::process::id());
            h.write_usize(chunk.as_ptr() as usize);
            let v = h.finish().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(target_os = "windows")]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // ERROR_ACCESS_DENIED (5) => process exists under higher privilege
            return std::io::Error::last_os_error().raw_os_error() == Some(5);
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        let _ = CloseHandle(h);
        ok && code == STILL_ACTIVE
    }
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let r = unsafe { kill(pid as i32, 0) };
    if r == 0 {
        return true;
    }
    // EPERM (1) means the process exists but belongs to another user
    std::io::Error::last_os_error().raw_os_error() == Some(1)
}

#[cfg(not(any(target_os = "windows", unix)))]
fn is_pid_alive(pid: u32) -> bool {
    pid != 0
}

fn set_owner_only_permissions(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn live_port_discovery_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    env::temp_dir().join(format!("droiddom_live_{}.port", safe))
}

pub fn control_gate_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    env::temp_dir().join(format!("droiddom_gate_{}.json", safe))
}

fn user_dismissed_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    env::temp_dir().join(format!("droiddom_dismissed_{}.flag", safe))
}

fn live_stderr_log_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    env::temp_dir().join(format!("droiddom_live_{}.log", safe))
}

fn mark_user_dismissed_with_owner(serial: &str, owner_pid: u32) {
    let rec = UserDismissedRecord {
        owner_pid,
        since_epoch_ms: now_epoch_ms(),
    };
    if let Ok(payload) = serde_json::to_string(&rec) {
        let _ = atomic_write_file(&user_dismissed_file(serial), payload.as_bytes());
    }
}

pub fn clear_user_dismissed_flag(serial: &str) {
    let _ = fs::remove_file(user_dismissed_file(serial));
}

fn is_dismissed_record_active<F>(rec: &UserDismissedRecord, now_ms: u64, pid_alive: F) -> bool
where
    F: Fn(u32) -> bool,
{
    if rec.owner_pid > 0 && !pid_alive(rec.owner_pid) {
        return false;
    }
    if rec.since_epoch_ms > 0 && now_ms.saturating_sub(rec.since_epoch_ms) > DISMISSED_TTL_MS {
        return false;
    }
    true
}

/// Checks session-scoped user dismissal marker; auto-expires when owning session PID is dead
/// or >24h old (`R2-P1-10`).
pub fn is_user_dismissed(serial: &str) -> bool {
    let path = user_dismissed_file(serial);
    let Ok(raw) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(rec) = serde_json::from_str::<UserDismissedRecord>(raw.trim()) else {
        let _ = fs::remove_file(&path);
        return false;
    };
    if !is_dismissed_record_active(&rec, now_epoch_ms(), is_pid_alive) {
        let _ = fs::remove_file(&path);
        return false;
    }
    true
}

fn write_discovery_record(record: &LiveDiscoveryRecord) -> Result<(), String> {
    let path = live_port_discovery_file(&record.serial);
    let body = serde_json::to_string(record).map_err(|e| e.to_string())?;
    atomic_write_file(&path, body.as_bytes())?;
    set_owner_only_permissions(&path);
    Ok(())
}

fn read_discovery_record(serial: &str) -> Option<LiveDiscoveryRecord> {
    let marker = live_port_discovery_file(serial);
    let txt = fs::read_to_string(&marker).ok()?;
    let rec = match serde_json::from_str::<LiveDiscoveryRecord>(txt.trim()) {
        Ok(r) => r,
        Err(_) => {
            let _ = fs::remove_file(&marker);
            return None;
        }
    };
    if rec.serial != serial {
        return None;
    }
    if rec.pid > 0 && !is_pid_alive(rec.pid) {
        let _ = fs::remove_file(&marker);
        return None;
    }
    Some(rec)
}

fn remove_discovery_if_owned(serial: &str, instance_id: &str) {
    let marker = live_port_discovery_file(serial);
    if let Ok(txt) = fs::read_to_string(&marker) {
        if let Ok(rec) = serde_json::from_str::<LiveDiscoveryRecord>(txt.trim()) {
            if rec.instance_id == instance_id {
                let _ = fs::remove_file(&marker);
            }
        } else {
            let _ = fs::remove_file(&marker);
        }
    }
}

fn find_port_owner_other_than(port: u16, target_serial: &str) -> Option<LiveDiscoveryRecord> {
    let entries = fs::read_dir(env::temp_dir()).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("droiddom_live_") || !name_str.ends_with(".port") {
            continue;
        }
        let Ok(txt) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(rec) = serde_json::from_str::<LiveDiscoveryRecord>(txt.trim()) else {
            continue;
        };
        if rec.port == port
            && rec.serial != target_serial
            && (rec.pid == 0 || is_pid_alive(rec.pid))
        {
            return Some(rec);
        }
    }
    None
}

/// Finds a verified alive Live Deck belonging to ANOTHER instance (`!ct_eq(rec.instance_id, my_instance_id)`)
/// that owns `target_serial` OR the same physical `target_hw_serial` across USB/Wi-Fi aliases (`P1-4`).
fn find_other_live_deck_owner(
    target_serial: &str,
    target_hw_serial: &str,
    my_instance_id: &str,
) -> Option<LiveDiscoveryRecord> {
    if let Some(rec) = read_discovery_record(target_serial)
        && !ct_eq(&rec.instance_id, my_instance_id)
        && probe_hub_control_gate(&rec, 150).is_ok()
    {
        return Some(rec);
    }
    if target_hw_serial.is_empty() {
        return None;
    }
    let entries = fs::read_dir(env::temp_dir()).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("droiddom_live_") || !name_str.ends_with(".port") {
            continue;
        }
        let Ok(txt) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(rec) = serde_json::from_str::<LiveDiscoveryRecord>(txt.trim()) else {
            continue;
        };
        if ct_eq(&rec.instance_id, my_instance_id) {
            continue;
        }
        if rec.pid > 0 && !is_pid_alive(rec.pid) {
            continue;
        }
        if let Ok(val) = probe_hub_control_gate(&rec, 150) {
            let owner_hw = val.get("hwSerial").and_then(|s| s.as_str()).unwrap_or("");
            if !owner_hw.is_empty() && owner_hw == target_hw_serial {
                return Some(rec);
            }
        }
    }
    None
}

fn focus_existing_live_deck(rec: &LiveDiscoveryRecord) {
    let _ = tiny_http_post_auth(rec.port, "/api/attention", Some(&rec.token), "{}", 250);
}

fn persist_control_gate_state(serial: &str, state: &ControlState) {
    let gate_path = control_gate_file(serial);
    if state.mode == "agent" {
        let _ = fs::remove_file(gate_path);
    } else if let Ok(payload) = serde_json::to_string(state) {
        let _ = atomic_write_file(&gate_path, payload.as_bytes());
        set_owner_only_permissions(&gate_path);
    }
}

/// Pure reconciliation helper (unit-testable with injected PID liveness predicate).
fn reconcile_gate_state_with<F>(mut state: ControlState, pid_alive: F) -> (ControlState, bool)
where
    F: Fn(u32) -> bool,
{
    match state.mode.as_str() {
        "user" => {
            if state.owner_pid > 0 && !pid_alive(state.owner_pid) {
                return (ControlState::default_agent(), true);
            }
            (state, false)
        }
        "handoff" => (state, false),
        _ => {
            state.mode = "agent".into();
            (state, false)
        }
    }
}

fn load_and_reconcile_persisted_gate(serial: &str) -> ControlState {
    let gate_path = control_gate_file(serial);
    let Ok(raw) = fs::read_to_string(&gate_path) else {
        return ControlState::default_agent();
    };
    let Ok(parsed) = serde_json::from_str::<ControlState>(&raw) else {
        let _ = fs::remove_file(&gate_path);
        return ControlState::default_agent();
    };
    let (reconciled, expired) = reconcile_gate_state_with(parsed, is_pid_alive);
    if expired {
        let _ = fs::remove_file(&gate_path);
    }
    reconciled
}

fn format_control_lockout_error(serial: &str, st: &ControlState, source: &str) -> String {
    let reason = if st.reason.is_empty() {
        "human control active"
    } else {
        st.reason.as_str()
    };
    let age_note = if st.since_epoch_ms > 0 {
        let secs = now_epoch_ms().saturating_sub(st.since_epoch_ms) / 1000;
        format!(" for {}s", secs)
    } else {
        String::new()
    };
    format!(
        "[DROID_USER_IN_CONTROL] Device '{}' ({}) is currently in `{}` mode{} ({}). Click 'Resume' in Live Deck (reopen via `droiddom -s {} mode visual` or `android_set_mode(mode='visual')`), run `droiddom -s {} resume`, or switch with `droiddom -s {} mode headless`.",
        serial, source, st.mode, age_note, reason, serial, serial, serial
    )
}

fn probe_hub_control_gate(rec: &LiveDiscoveryRecord, timeout_ms: u64) -> Result<Value, String> {
    let body = tiny_http_get_auth(rec.port, "/api/control-gate", Some(&rec.token), timeout_ms)?;
    let val: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid control-gate JSON: {}", e))?;
    let resp_serial = val.get("serial").and_then(|s| s.as_str()).unwrap_or("");
    if resp_serial != rec.serial {
        return Err(format!(
            "Live Deck on port {} belongs to '{}', not '{}'",
            rec.port, resp_serial, rec.serial
        ));
    }
    Ok(val)
}

/// Returns the authoritative live/persisted control state for `serial`.
pub fn get_live_control_state(serial: &str) -> ControlState {
    let persisted = load_and_reconcile_persisted_gate(serial);
    if let Some(rec) = read_discovery_record(serial)
        && let Ok(val) = probe_hub_control_gate(&rec, 180)
    {
        return ControlState {
            mode: val
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("agent")
                .to_string(),
            reason: val
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            since_epoch_ms: val
                .get("since_epoch_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            owner_pid: val
                .get("owner_pid")
                .and_then(|v| v.as_u64())
                .unwrap_or(rec.pid as u64) as u32,
        };
    }
    persisted
}

/// Polls until human clicks Resume (control mode returns to `"agent"`) or `timeout_s` expires.
pub fn wait_for_handoff_resume(serial: &str, timeout_s: u64) -> Result<ControlState, String> {
    validate_serial(serial)?;
    let deadline = Instant::now() + Duration::from_secs(timeout_s.max(1));
    loop {
        let st = get_live_control_state(serial);
        if st.mode == "agent" {
            return Ok(st);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "[DROID_HANDOFF_TIMEOUT] Device '{}' remained in `{}` mode after {}s ({}). Click 'Resume' (reopen via `droiddom -s {} mode visual` / `android_set_mode(mode='visual')`) or run `droiddom -s {} resume`.",
                serial, st.mode, timeout_s, st.reason, serial, serial
            ));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

/// Checks if human takeover (`user`) or `handoff` is active (via persisted host gate or live hub).
/// Fails CLOSED if an alive Live Deck hub for `serial` cannot be reached.
pub fn enforce_live_control_gate(serial: &str) -> Result<(), String> {
    let persisted = load_and_reconcile_persisted_gate(serial);
    if persisted.mode == "user" || persisted.mode == "handoff" {
        return Err(format_control_lockout_error(
            serial,
            &persisted,
            "host gate",
        ));
    }

    let Some(rec) = read_discovery_record(serial) else {
        return Ok(());
    };
    match probe_hub_control_gate(&rec, 250) {
        Ok(val) => {
            let st = ControlState {
                mode: val
                    .get("mode")
                    .and_then(|m| m.as_str())
                    .unwrap_or("agent")
                    .to_string(),
                reason: val
                    .get("reason")
                    .and_then(|r| r.as_str())
                    .unwrap_or("")
                    .to_string(),
                since_epoch_ms: val
                    .get("since_epoch_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                owner_pid: val
                    .get("owner_pid")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(rec.pid as u64) as u32,
            };
            if st.mode == "user" || st.mode == "handoff" {
                return Err(format_control_lockout_error(serial, &st, "Live Deck"));
            }
            Ok(())
        }
        Err(err) => {
            if rec.pid > 0 && !is_pid_alive(rec.pid) {
                remove_discovery_if_owned(serial, &rec.instance_id);
                return Ok(());
            }
            Err(format!(
                "[DROID_USER_IN_CONTROL] Live Deck for '{}' (pid {}, port {}) is unreachable ({}); failing closed to protect human control. Click 'Resume', run `droiddom -s {} resume`, or `droiddom -s {} mode headless`.",
                serial, rec.pid, rec.port, err, serial, serial
            ))
        }
    }
}

/// Emits real-time cursor/laser/action telemetry to `droiddom live` if active.
pub fn emit_live_telemetry(serial: &str, event: Value) {
    let Some(rec) = read_discovery_record(serial) else {
        return;
    };
    let body = event.to_string();
    let _ = tiny_http_post_auth(rec.port, "/api/telemetry", Some(&rec.token), &body, 60);
}

/// Explicitly sets control state (`agent` | `user` | `handoff`) from CLI or MCP (works in Headless & Visual!).
pub fn set_live_control_state(
    serial_opt: Option<&str>,
    ui_port_override: Option<u16>,
    mode: &str,
    reason: &str,
) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    validate_serial(&serial)?;
    if !matches!(mode, "agent" | "user" | "handoff") {
        return Err(format!(
            "Invalid control mode '{}'; expected 'agent', 'user', or 'handoff'.",
            mode
        ));
    }

    let since = if mode == "agent" { 0 } else { now_epoch_ms() };
    let persisted_state = ControlState {
        mode: mode.to_string(),
        reason: reason.to_string(),
        since_epoch_ms: since,
        owner_pid: 0,
    };
    persist_control_gate_state(&serial, &persisted_state);

    if mode == "agent" {
        crate::adb_ops::cancel_android_handoff_notification(&serial);
    }

    let body = json!({
        "mode": mode,
        "reason": reason
    })
    .to_string();

    let rec_opt = read_discovery_record(&serial);
    if let Some(rec) = rec_opt {
        let port = ui_port_override.unwrap_or(rec.port);
        if port == rec.port
            && let Ok(live_resp) =
                tiny_http_post_auth(port, "/api/control", Some(&rec.token), &body, 400)
        {
            if let Ok(mut v) = serde_json::from_str::<Value>(&live_resp) {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("serial".into(), json!(serial));
                    if !obj.contains_key("delivered_via") {
                        obj.insert("delivered_via".into(), json!(["overlay"]));
                    }
                }
                return Ok(v.to_string());
            }
            return Ok(live_resp);
        }
    }

    if mode == "handoff" {
        let notified = crate::adb_ops::post_android_handoff_notification(&serial, reason);
        let delivered_via = if notified {
            vec!["android_notification"]
        } else {
            vec!["none"]
        };
        Ok(json!({
            "ok": true,
            "serial": serial,
            "mode": mode,
            "reason": reason,
            "since_epoch_ms": since,
            "headless_gate": true,
            "delivered_via": delivered_via
        })
        .to_string())
    } else {
        Ok(json!({
            "ok": true,
            "serial": serial,
            "mode": mode,
            "reason": reason,
            "since_epoch_ms": since,
            "headless_gate": true,
            "delivered_via": ["gate_file"]
        })
        .to_string())
    }
}

fn launch_failure_cache() -> &'static Mutex<HashMap<String, (Instant, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read_last_log_line(path: &std::path::Path) -> Option<String> {
    let txt = fs::read_to_string(path).ok()?;
    txt.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|s| s.chars().take(240).collect())
}

/// Ensures a detached background `droiddom live` hub is running for `Visual` mode.
#[allow(dead_code)]
pub fn ensure_background_visual_deck(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    ui_port: u16,
    open_window: bool,
) -> Result<u16, String> {
    ensure_background_visual_deck_with_parent(
        serial_opt,
        privilege,
        ui_port,
        open_window,
        None,
        false,
    )
}

/// Ensures a detached background `droiddom live` hub is running for `Visual` mode, with
/// optional parent-PID lifecycle coupling and user-dismissal respect.
pub fn ensure_background_visual_deck_with_parent(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    ui_port: u16,
    open_window: bool,
    parent_pid: Option<u32>,
    force_reopen: bool,
) -> Result<u16, String> {
    ensure_background_visual_deck_detailed(
        serial_opt,
        privilege,
        ui_port,
        open_window,
        parent_pid,
        force_reopen,
    )
    .map(|o| o.port)
}

/// Ensures a detached background `droiddom live` hub is running for `Visual` mode and reports
/// whether this caller spawned the hub (`spawned_by_caller`) along with its `instance_id` (`R2-P1-14`).
pub fn ensure_background_visual_deck_detailed(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    ui_port: u16,
    open_window: bool,
    parent_pid: Option<u32>,
    force_reopen: bool,
) -> Result<EnsureDeckOutcome, String> {
    let serial = resolve_serial(serial_opt)?;
    validate_serial(&serial)?;

    if force_reopen {
        clear_user_dismissed_flag(&serial);
        if let Ok(mut cache) = launch_failure_cache().lock() {
            cache.remove(&serial);
        }
    }

    // 1. Reuse already-running hub strictly verified for THIS serial (spawned_by_caller = false!)
    if let Some(existing) = read_discovery_record(&serial)
        && probe_hub_control_gate(&existing, 120).is_ok()
        && (ui_port == 0 || existing.port == ui_port)
    {
        if open_window && force_reopen {
            focus_existing_live_deck(&existing);
        }
        return Ok(EnsureDeckOutcome {
            port: existing.port,
            spawned_by_caller: false,
            instance_id: existing.instance_id,
        });
    }

    // 2. Respect explicit session-scoped user dismissal unless caller explicitly forces reopen
    if open_window && !force_reopen && is_user_dismissed(&serial) {
        return Err(format!(
            "[DROID_OVERLAY_DISMISSED] Visual Deck for '{}' was closed by user; staying headless. Run `droiddom -s {} mode visual` to reopen.",
            serial, serial
        ));
    }

    // 3. Respect launch failure cooldown on automatic checks (avoid repeated stalls)
    if !force_reopen
        && let Ok(cache) = launch_failure_cache().lock()
        && let Some((ts, msg)) = cache.get(&serial)
        && ts.elapsed() < Duration::from_secs(LAUNCH_FAILURE_COOLDOWN_SECS)
    {
        return Err(msg.clone());
    }

    // 4. If a fixed port > 0 was explicitly requested, NEVER adopt another device's hub!
    if ui_port > 0 {
        if let Some(owner) = find_port_owner_other_than(ui_port, &serial) {
            return Err(format!(
                "Port {} is already occupied by Live Deck for device '{}' (pid {}). Pass `--port 0` for automatic per-device port isolation.",
                ui_port, owner.serial, owner.pid
            ));
        }
        if TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], ui_port)),
            Duration::from_millis(60),
        )
        .is_ok()
        {
            return Err(format!(
                "Port {} is already in use by another process (not Live Deck for '{}'). Pass `--port 0` for automatic per-device port isolation.",
                ui_port, serial
            ));
        }
    }

    let exe = env::current_exe().map_err(|e| format!("Failed resolving current exe: {}", e))?;
    let priv_str = match privilege {
        PrivilegeMode::Auto => "auto",
        PrivilegeMode::Root => "root",
        PrivilegeMode::Shell => "shell",
    };

    let log_path = live_stderr_log_file(&serial);
    let build_cmd = |with_breakaway: bool| -> Result<Command, String> {
        let mut cmd = Command::new(&exe);
        cmd.args([
            "-s",
            &serial,
            "-p",
            priv_str,
            "live",
            "--port",
            &ui_port.to_string(),
        ]);
        if !open_window {
            cmd.arg("--no-open");
        }
        if let Some(ppid) = parent_pid.filter(|&p| p > 0) {
            cmd.env("DROIDDOM_PARENT_PID", ppid.to_string());
        }
        let log_file = File::create(&log_path)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log_file);

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            let mut flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
            if with_breakaway {
                flags |= CREATE_BREAKAWAY_FROM_JOB;
            }
            cmd.creation_flags(flags);
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = with_breakaway;
        }
        Ok(cmd)
    };

    // Spawn directly with native OS process flags (ZERO PowerShell/WMI command injection!)
    let mut child = match build_cmd(true)?.spawn() {
        Ok(c) => c,
        Err(e) if e.raw_os_error() == Some(5) => build_cmd(false)?
            .spawn()
            .map_err(|e2| format!("Failed spawning background visual deck: {}", e2))?,
        Err(e) => return Err(format!("Failed spawning background visual deck: {}", e)),
    };
    let child_pid = child.id();

    let deadline = Instant::now() + Duration::from_millis(4500);
    while Instant::now() < deadline {
        if let Some(rec) = read_discovery_record(&serial)
            && rec.pid == child_pid
            && probe_hub_control_gate(&rec, 120).is_ok()
        {
            return Ok(EnsureDeckOutcome {
                port: rec.port,
                spawned_by_caller: true,
                instance_id: rec.instance_id,
            });
        }
        if let Ok(Some(status)) = child.try_wait() {
            // If a concurrent launch for the same serial won the race and is healthy, adopt it
            if let Some(rec) = read_discovery_record(&serial)
                && (ui_port == 0 || rec.port == ui_port)
                && probe_hub_control_gate(&rec, 120).is_ok()
            {
                return Ok(EnsureDeckOutcome {
                    port: rec.port,
                    spawned_by_caller: false,
                    instance_id: rec.instance_id,
                });
            }
            let tail = read_last_log_line(&log_path)
                .map(|l| format!(" | log: {}", l))
                .unwrap_or_default();
            let err = format!(
                "Background Visual Deck exited early ({}) [stderr log: {}]{}",
                status,
                log_path.display(),
                tail
            );
            if let Ok(mut cache) = launch_failure_cache().lock() {
                cache.insert(serial.clone(), (Instant::now(), err.clone()));
            }
            return Err(err);
        }
        thread::sleep(Duration::from_millis(60));
    }

    let tail = read_last_log_line(&log_path)
        .map(|l| format!(" | last log: {}", l))
        .unwrap_or_default();
    let err = format!(
        "Timed out waiting for background Visual Deck for '{}' [stderr log: {}]{}",
        serial,
        log_path.display(),
        tail
    );
    if let Ok(mut cache) = launch_failure_cache().lock() {
        cache.insert(serial, (Instant::now(), err.clone()));
    }
    Err(err)
}

fn shutdown_discovery_record(serial: &str, rec: &LiveDiscoveryRecord) -> Option<u16> {
    let port = rec.port;
    let res = tiny_http_post_auth(port, "/api/shutdown", Some(&rec.token), "{}", 400);
    if res.is_ok() {
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if rec.pid == 0 || !is_pid_alive(rec.pid) {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        remove_discovery_if_owned(serial, &rec.instance_id);
        return Some(port);
    }
    if rec.pid > 0 && !is_pid_alive(rec.pid) {
        remove_discovery_if_owned(serial, &rec.instance_id);
    }
    None
}

/// Gracefully shuts down any detached Visual Deck hub for `serial`, switching back to Headless mode.
pub fn stop_background_visual_deck(serial_opt: Option<&str>) -> Result<Option<u16>, String> {
    let serial = resolve_serial(serial_opt)?;
    validate_serial(&serial)?;
    let Some(rec) = read_discovery_record(&serial) else {
        return Ok(None);
    };
    Ok(shutdown_discovery_record(&serial, &rec))
}

/// Gracefully shuts down a Visual Deck ONLY if the active hub's verified `instance_id` matches
/// `expected_instance_id` — prevents MCP EOF from killing an adopted CLI/user Live Deck (`R2-P1-14`).
pub fn stop_background_visual_deck_if_instance(
    serial: &str,
    expected_instance_id: &str,
) -> Result<Option<u16>, String> {
    validate_serial(serial)?;
    if expected_instance_id.is_empty() {
        return Ok(None);
    }
    let Some(rec) = read_discovery_record(serial) else {
        return Ok(None);
    };
    if !ct_eq(&rec.instance_id, expected_instance_id) {
        return Ok(None);
    }
    // Verify the live process itself reports matching instance_id before sending shutdown
    if let Ok(val) = probe_hub_control_gate(&rec, 150) {
        let live_id = val
            .get("instance_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !ct_eq(live_id, expected_instance_id) {
            return Ok(None);
        }
    }
    Ok(shutdown_discovery_record(serial, &rec))
}

pub fn query_visual_deck_url(serial: &str) -> Option<String> {
    let rec = read_discovery_record(serial)?;
    if probe_hub_control_gate(&rec, 100).is_ok() {
        Some(format!("http://127.0.0.1:{}", rec.port))
    } else {
        None
    }
}

#[allow(dead_code)]
pub fn run_live_server(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    ui_port: u16,
    auto_open_window: bool,
    auto_wake: bool,
) -> Result<(), String> {
    run_live_server_with_parent(
        serial_opt,
        privilege,
        ui_port,
        auto_open_window,
        auto_wake,
        None,
    )
}

pub fn run_live_server_with_parent(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    ui_port: u16,
    auto_open_window: bool,
    auto_wake: bool,
    parent_pid: Option<u32>,
) -> Result<(), String> {
    debug_assert_eq!(
        compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    let mut boot_client = DaemonClient::connect_or_spawn(serial_opt, privilege)?;
    let serial = boot_client.serial.clone();
    validate_serial(&serial)?;
    if auto_wake {
        let _ = boot_client.request("wake");
    }

    let initial_prefs = load_user_prefs();
    let _ = boot_client.request(&format!(
        "stream_config\t{}\t{}\t{}",
        initial_prefs.max_edge, initial_prefs.bitrate, initial_prefs.fps
    ));

    let info_raw = boot_client.request("info")?;
    let video_fwd_port = ensure_video_forward_port(&serial)?;

    let bind_addr = format!("127.0.0.1:{}", ui_port);
    let listener = TcpListener::bind(&bind_addr)
        .map_err(|e| format!("Failed binding Live Deck on {}: {}", bind_addr, e))?;
    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("Failed reading bound address: {}", e))?
        .port();

    let token = generate_random_hex_128();
    let instance_id = generate_random_hex_128();
    let discovery = LiveDiscoveryRecord {
        port: actual_port,
        serial: serial.clone(),
        pid: std::process::id(),
        instance_id: instance_id.clone(),
        token: token.clone(),
    };
    write_discovery_record(&discovery)?;
    let marker_file = live_port_discovery_file(&serial);

    let info_v: Value = serde_json::from_str(&info_raw).unwrap_or_else(|_| json!({}));
    let model = info_v
        .get("model")
        .and_then(|s| s.as_str())
        .unwrap_or("Android")
        .to_string();
    let rom = info_v
        .get("rom")
        .and_then(|s| s.as_str())
        .unwrap_or("-")
        .to_string();
    let mut android_version = info_v
        .get("androidVersion")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let init_screen_off = info_v
        .get("screenPowerOff")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let init_w = info_v
        .get("screenW")
        .and_then(|v| v.as_u64())
        .unwrap_or(1080) as u32;
    let init_h = info_v
        .get("screenH")
        .and_then(|v| v.as_u64())
        .unwrap_or(2400) as u32;
    let init_rot = info_v.get("rotation").and_then(|v| v.as_i64()).unwrap_or(0) as i32;

    let mut hw_serial = String::new();
    if let Ok(devs) = list_adb_devices_detailed(true)
        && let Some(cur) = devs.iter().find(|d| d.serial == serial)
    {
        hw_serial = cur.hw_serial.clone();
        if android_version.is_empty() {
            android_version = cur.android_version.clone();
        }
    }

    let mut initial_control = load_and_reconcile_persisted_gate(&serial);
    if initial_control.mode == "user" {
        initial_control.owner_pid = std::process::id();
        persist_control_gate_state(&serial, &initial_control);
    }

    let effective_parent_pid = parent_pid
        .or_else(|| {
            env::var("DROIDDOM_PARENT_PID")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
        })
        .filter(|&p| p > 0);

    let url = format!("http://127.0.0.1:{}", actual_port);
    println!("DroidDOM v0.4 Live Overlay");
    println!("  Device  : {} ({} · {})", serial, model, rom);
    println!(
        "  Stream  : {}fps H.264 (127.0.0.1:{} -> device:27919)",
        initial_prefs.fps, video_fwd_port
    );
    println!("  Overlay : {}", url);

    let initial_pinned = initial_prefs.pinned;
    let overlay_proxy = Arc::new(Mutex::new(None));
    let hub = Arc::new(LiveHub {
        serial: RwLock::new(serial.clone()),
        active_hw_serial: RwLock::new(hw_serial),
        active_model: RwLock::new(model.clone()),
        active_rom: RwLock::new(rom),
        active_android_version: RwLock::new(android_version),
        conn_state: RwLock::new("connected".into()),
        session_epoch: AtomicU64::new(1),
        screen_power_off: AtomicBool::new(init_screen_off),
        logs: Mutex::new(VecDeque::with_capacity(MAX_HUB_LOGS)),
        prefs: Mutex::new(initial_prefs),
        device_switch_lock: Mutex::new(()),
        cleanup_state: (Mutex::new(CleanupPhase::Running), Condvar::new()),
        privilege,
        port: actual_port,
        instance_id,
        token,
        owner_parent_pid: effective_parent_pid,
        video_fwd_port: Mutex::new(video_fwd_port),
        control: Mutex::new(initial_control),
        viewport: Mutex::new((init_w.max(1), init_h.max(1), init_rot)),
        input_lock: Mutex::new(()),
        xray_state: Mutex::new(None),
        next_xray_scan_id: AtomicU64::new(0),
        stream: Mutex::new(StreamCoordinator::new()),
        next_client_id: AtomicU64::new(1),
        active_conns: AtomicUsize::new(0),
        shutdown_flag: AtomicBool::new(false),
        overlay_proxy: Arc::clone(&overlay_proxy),
    });

    hub.push_log(
        "info",
        format!(
            "Live Deck connected to {} ({} · {})",
            serial,
            model,
            infer_transport(&serial)
        ),
    );
    spawn_device_watcher_thread(Arc::clone(&hub));

    if let Some(ppid) = effective_parent_pid {
        let wd_hub = Arc::clone(&hub);
        thread::spawn(move || {
            while !wd_hub.shutdown_flag.load(Ordering::SeqCst) {
                if !is_pid_alive(ppid) {
                    // Run serialized cleanup FIRST before waking Tao exit (`P1-2`)
                    wd_hub.graceful_shutdown(false);
                    if let Ok(guard) = wd_hub.overlay_proxy.lock()
                        && let Some(proxy) = guard.as_ref()
                    {
                        let _ = proxy.send_event(crate::overlay_win::OverlayCmd::Shutdown);
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(1500));
            }
        });
    }

    let accept_hub = Arc::clone(&hub);
    let accept_handle = thread::spawn(move || {
        for incoming in listener.incoming() {
            if accept_hub.shutdown_flag.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = incoming else { continue };
            if accept_hub.shutdown_flag.load(Ordering::SeqCst) {
                break;
            }
            stream.set_nodelay(true).ok();
            let prev = accept_hub.active_conns.fetch_add(1, Ordering::SeqCst);
            if prev >= MAX_CONCURRENT_CONNS {
                accept_hub.active_conns.fetch_sub(1, Ordering::SeqCst);
                let _ = write_http_response(
                    &mut stream,
                    503,
                    "application/json",
                    br#"{"ok":false,"error":"Too many concurrent connections"}"#,
                );
                continue;
            }
            let hub_clone = Arc::clone(&accept_hub);
            thread::spawn(move || {
                struct ConnGuard(Arc<LiveHub>);
                impl Drop for ConnGuard {
                    fn drop(&mut self) {
                        self.0.active_conns.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _guard = ConnGuard(Arc::clone(&hub_clone));
                if let Err(err) = handle_http_or_ws(stream, hub_clone) {
                    let _ = err;
                }
            });
        }
    });

    if auto_open_window {
        let pin_hub = Arc::clone(&hub);
        let on_pin_change: Box<dyn Fn(bool) + Send> = Box::new(move |pinned| {
            let updated = match update_and_persist_prefs(&json!({ "pinned": pinned })) {
                Ok(merged) => {
                    *pin_hub.prefs.lock().unwrap() = merged.clone();
                    merged
                }
                Err(_) => {
                    let mut p = pin_hub.prefs.lock().unwrap();
                    p.pinned = pinned;
                    p.clone()
                }
            };
            pin_hub.broadcast_text(
                &json!({
                    "type": "prefs_update",
                    "pinned": updated.pinned,
                    "mouseShortcuts": updated.mouse_shortcuts,
                    "qualityPreset": updated.quality_preset,
                    "maxEdge": updated.max_edge,
                    "bitrate": updated.bitrate,
                    "fps": updated.fps,
                    "wifiPort": updated.wifi_port
                })
                .to_string(),
            );
        });
        let close_hub = Arc::clone(&hub);
        let on_close: Box<dyn FnOnce(bool) + Send> = Box::new(move |user_initiated| {
            close_hub.graceful_shutdown(user_initiated);
        });
        if let Err(err) = crate::overlay_win::run_transparent_overlay(
            &url,
            (init_w.max(1), init_h.max(1), init_rot),
            initial_pinned,
            overlay_proxy,
            marker_file,
            Some(on_pin_change),
            Some(on_close),
        ) {
            eprintln!(
                "[DroidDOM] Transparent native overlay unavailable ({}), falling back to standalone app window.",
                err
            );
            launch_standalone_deck_window(&url, init_w > init_h);
            let _ = accept_handle.join();
        }
    } else {
        let _ = accept_handle.join();
    }

    hub.graceful_shutdown(false);
    Ok(())
}

fn launch_standalone_deck_window(url: &str, is_landscape: bool) {
    #[cfg(target_os = "windows")]
    {
        let app_arg = format!("--app={}", url);
        let win_size = if is_landscape {
            "--window-size=920,560"
        } else {
            "--window-size=500,860"
        };
        let edge_paths = [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        ];
        for p in edge_paths {
            if std::path::Path::new(p).exists() {
                let mut cmd = Command::new(p);
                cmd.args([&app_arg, win_size]);
                crate::adb_ops::apply_no_window(&mut cmd);
                if cmd.spawn().is_ok() {
                    return;
                }
            }
        }
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        crate::adb_ops::apply_no_window(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = is_landscape;
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = is_landscape;
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

fn validate_host_header(host: Option<&str>, port: u16) -> bool {
    let Some(h) = host else {
        return false;
    };
    let hl = h.trim().to_ascii_lowercase();
    hl == format!("127.0.0.1:{}", port) || hl == format!("localhost:{}", port)
}

fn validate_origin_header(origin: Option<&str>, port: u16) -> bool {
    let Some(o) = origin else {
        return true;
    };
    let ol = o.trim().to_ascii_lowercase();
    ol == format!("http://127.0.0.1:{}", port) || ol == format!("http://localhost:{}", port)
}

fn is_json_content_type(ct: Option<&str>) -> bool {
    let Some(raw) = ct else {
        return false;
    };
    let main = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    main == "application/json"
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(v) = u8::from_str_radix(hex, 16)
            {
                out.push(v);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_query_param(raw_path: &str, key: &str) -> Option<String> {
    let query = raw_path.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(percent_decode(v));
        }
    }
    None
}

fn inject_deck_bootstrap(html: &str, token: &str, serial: &str, model: &str) -> String {
    let tok_js = serde_json::to_string(token)
        .unwrap_or_else(|_| "\"\"".into())
        .replace("</", "<\\/");
    let ser_js = serde_json::to_string(serial)
        .unwrap_or_else(|_| "\"\"".into())
        .replace("</", "<\\/");
    let mod_js = serde_json::to_string(model)
        .unwrap_or_else(|_| "\"\"".into())
        .replace("</", "<\\/");
    let script = format!(
        "<script>window.__DROIDDOM_TOKEN={};window.__DROIDDOM_SERIAL={};window.__DROIDDOM_MODEL={};</script>",
        tok_js, ser_js, mod_js
    );
    if let Some(pos) = html.find("<head>") {
        let insert_at = pos + "<head>".len();
        let mut out = String::with_capacity(html.len() + script.len() + 2);
        out.push_str(&html[..insert_at]);
        out.push('\n');
        out.push_str(&script);
        out.push_str(&html[insert_at..]);
        out
    } else {
        format!("{}{}", script, html)
    }
}

#[derive(Debug)]
struct ParsedHttpHead {
    method: String,
    raw_path: String,
    path: String,
    content_len: usize,
    host: Option<String>,
    origin: Option<String>,
    content_type: Option<String>,
    auth_token: Option<String>,
    ws_key: Option<String>,
}

fn parse_http_head<R: BufRead>(reader: &mut R) -> Result<Option<ParsedHttpHead>, (u16, String)> {
    let mut total_bytes: usize = 0;
    let mut req_line = String::new();
    let n =
        read_bounded_line(reader, &mut req_line, MAX_HTTP_HEADER_BYTES).map_err(|e| (431, e))?;
    if n == 0 {
        return Ok(None);
    }
    total_bytes += n;

    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Err((400, "Malformed HTTP request line".into()));
    }
    let method = parts[0].to_string();
    let raw_path = parts[1].to_string();
    let path = raw_path.split('?').next().unwrap_or(&raw_path).to_string();

    let mut content_len: usize = 0;
    let mut host: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut auth_token: Option<String> = None;
    let mut ws_key: Option<String> = None;

    for _ in 0..MAX_HTTP_HEADERS {
        let remaining = MAX_HTTP_HEADER_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err((431, "HTTP headers exceed 16 KiB limit".into()));
        }
        let mut line = String::new();
        let ln = read_bounded_line(reader, &mut line, remaining).map_err(|e| (431, e))?;
        total_bytes += ln;
        if ln == 0 || line == "\r\n" || line == "\n" {
            return Ok(Some(ParsedHttpHead {
                method,
                raw_path,
                path,
                content_len,
                host,
                origin,
                content_type,
                auth_token,
                ws_key,
            }));
        }
        if let Some((k, v)) = line.split_once(':') {
            let key_lower = k.trim().to_ascii_lowercase();
            let val_trim = v.trim();
            match key_lower.as_str() {
                "content-length" => {
                    content_len = val_trim
                        .parse::<usize>()
                        .map_err(|_| (400, "Invalid Content-Length".into()))?;
                }
                "host" => host = Some(val_trim.to_string()),
                "origin" => origin = Some(val_trim.to_string()),
                "content-type" => content_type = Some(val_trim.to_string()),
                "x-droiddom-token" => auth_token = Some(val_trim.to_string()),
                "sec-websocket-key" => ws_key = Some(val_trim.to_string()),
                _ => {}
            }
        }
    }

    Err((431, "Too many HTTP headers".into()))
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> Result<usize, String> {
    let mut raw = Vec::new();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited
        .read_until(b'\n', &mut raw)
        .map_err(|e| format!("HTTP read error: {}", e))?;
    if n > max_bytes {
        return Err("HTTP header line exceeds 16 KiB limit".into());
    }
    *buf = String::from_utf8_lossy(&raw).into_owned();
    Ok(n)
}

fn handle_http_or_ws(mut stream: TcpStream, hub: Arc<LiveHub>) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_millis(5000)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_millis(5000)))
        .ok();
    let cloned = stream.try_clone().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(cloned);

    let head = match parse_http_head(&mut reader) {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(()),
        Err((code, msg)) => {
            let body = json!({ "ok": false, "error": msg }).to_string();
            return write_http_response(&mut stream, code, "application/json", body.as_bytes());
        }
    };

    if !validate_host_header(head.host.as_deref(), hub.port) {
        return write_http_response(
            &mut stream,
            403,
            "application/json",
            br#"{"ok":false,"error":"Forbidden Host header"}"#,
        );
    }
    if !validate_origin_header(head.origin.as_deref(), hub.port) {
        return write_http_response(
            &mut stream,
            403,
            "application/json",
            br#"{"ok":false,"error":"Forbidden Origin header"}"#,
        );
    }

    if head.method == "GET" && head.path == "/ws" {
        let query_tok = extract_query_param(&head.raw_path, "token");
        let provided = query_tok.as_deref().or(head.auth_token.as_deref());
        let authorized = provided.is_some_and(|t| ct_eq(t, &hub.token));
        if !authorized {
            return write_http_response(
                &mut stream,
                401,
                "application/json",
                br#"{"ok":false,"error":"Unauthorized WebSocket token"}"#,
            );
        }
        let Some(key) = head.ws_key else {
            return write_http_response(
                &mut stream,
                400,
                "application/json",
                br#"{"ok":false,"error":"Missing Sec-WebSocket-Key"}"#,
            );
        };
        return serve_websocket_client(stream, hub, &key);
    }

    if head.content_len > MAX_HTTP_BODY_BYTES {
        return write_http_response(
            &mut stream,
            413,
            "application/json",
            br#"{"ok":false,"error":"Request body exceeds 1 MiB limit"}"#,
        );
    }

    if head.path.starts_with("/api/") {
        let authorized = head
            .auth_token
            .as_deref()
            .is_some_and(|t| ct_eq(t, &hub.token));
        if !authorized {
            return write_http_response(
                &mut stream,
                401,
                "application/json",
                br#"{"ok":false,"error":"Missing or invalid X-DroidDOM-Token"}"#,
            );
        }
        if head.method == "POST"
            && head.content_len > 0
            && !is_json_content_type(head.content_type.as_deref())
        {
            return write_http_response(
                &mut stream,
                415,
                "application/json",
                br#"{"ok":false,"error":"POST /api/* requires Content-Type: application/json"}"#,
            );
        }
    }

    let mut body_bytes = vec![0u8; head.content_len];
    if !body_bytes.is_empty()
        && let Err(e) = reader.read_exact(&mut body_bytes)
    {
        let body =
            json!({ "ok": false, "error": format!("Incomplete request body: {}", e) }).to_string();
        return write_http_response(&mut stream, 400, "application/json", body.as_bytes());
    }
    let body_str = String::from_utf8_lossy(&body_bytes);

    match dispatch_http_route(&head.method, &head.path, &body_str, &hub, &mut stream) {
        Ok(()) => Ok(()),
        Err((status, msg)) => {
            let err_json = json!({ "ok": false, "error": msg }).to_string();
            write_http_response(&mut stream, status, "application/json", err_json.as_bytes())
        }
    }
}

fn check_session_epoch_or_409(
    stream: &mut TcpStream,
    hub: &LiveHub,
    v: &Value,
) -> Result<bool, (u16, String)> {
    if let Some(req_epoch) = v.get("sessionEpoch").and_then(|n| n.as_u64()) {
        let cur_epoch = hub.current_session_epoch();
        if req_epoch != cur_epoch {
            let body = json!({
                "ok": false,
                "code": "STALE_SESSION",
                "error": "Active device session changed; stale request dropped",
                "sessionEpoch": cur_epoch
            })
            .to_string();
            write_http_response(stream, 409, "application/json", body.as_bytes())
                .map_err(|e| (500, e))?;
            return Ok(false);
        }
    }
    Ok(true)
}

fn dispatch_http_route(
    method: &str,
    path: &str,
    body_str: &str,
    hub: &Arc<LiveHub>,
    stream: &mut TcpStream,
) -> Result<(), (u16, String)> {
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let serial = hub.active_serial();
            let model = hub.active_model();
            let html = inject_deck_bootstrap(LIVE_DECK_HTML, &hub.token, &serial, &model);
            write_http_response(stream, 200, "text/html; charset=utf-8", html.as_bytes())
                .map_err(|e| (500, e))
        }

        ("GET", "/api/control-gate") | ("GET", "/api/health") => {
            let serial = hub.active_serial();
            let hw_serial = hub.active_hw_serial();
            let model = hub.active_model();
            let rom = hub.active_rom();
            let android_version = hub.active_android_version();
            let conn_state = hub.current_conn_state();
            let session_epoch = hub.current_session_epoch();
            let screen_power_off = hub.screen_power_off.load(Ordering::SeqCst);
            let st = hub.control.lock().unwrap().clone();
            let (phys_w, phys_h, rotation) = *hub.viewport.lock().unwrap();
            let j = json!({
                "ok": true,
                "serial": serial,
                "hwSerial": hw_serial,
                "model": model,
                "rom": rom,
                "androidVersion": android_version,
                "transport": infer_transport(&serial),
                "connState": conn_state,
                "sessionEpoch": session_epoch,
                "screenPowerOff": screen_power_off,
                "instance_id": hub.instance_id,
                "pid": std::process::id(),
                "mode": st.mode,
                "reason": st.reason,
                "since_epoch_ms": st.since_epoch_ms,
                "owner_pid": st.owner_pid,
                "physW": phys_w,
                "physH": phys_h,
                "rotation": rotation
            })
            .to_string();
            write_http_response(stream, 200, "application/json", j.as_bytes()).map_err(|e| (500, e))
        }

        ("POST", "/api/attention") => {
            if let Ok(guard) = hub.overlay_proxy.lock()
                && let Some(proxy) = guard.as_ref()
            {
                let _ = proxy.send_event(crate::overlay_win::OverlayCmd::Attention);
            }
            let out = json!({
                "ok": true,
                "focused": true,
                "serial": hub.active_serial()
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("GET", "/api/devices") => {
            let devices = list_adb_devices_detailed(true).map_err(|e| (502, e))?;
            let out = hub.build_devices_payload(&devices, None).to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/device/switch") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let target_serial = v
                .get("serial")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "Missing target `serial`".to_string()))?;
            validate_serial(target_serial).map_err(|e| (400, e))?;
            match hub.switch_active_device(target_serial) {
                Ok(res) => {
                    write_http_response(stream, 200, "application/json", res.to_string().as_bytes())
                        .map_err(|e| (500, e))
                }
                Err(SwitchDeviceError::OwnedByOther {
                    owner_port,
                    owner_serial,
                }) => {
                    let body = json!({
                        "ok": false,
                        "code": "DEVICE_OWNED",
                        "error": format!(
                            "Device '{}' is already open in another Live Deck window (:{})",
                            owner_serial, owner_port
                        ),
                        "ownerPort": owner_port,
                        "ownerSerial": owner_serial
                    })
                    .to_string();
                    write_http_response(stream, 409, "application/json", body.as_bytes())
                        .map_err(|e| (500, e))
                }
                Err(SwitchDeviceError::Failed(e)) => Err((502, e)),
            }
        }

        ("POST", "/api/device/open-window") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let target_serial = v
                .get("serial")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "Missing target `serial`".to_string()))?;
            validate_serial(target_serial).map_err(|e| (400, e))?;

            // If target or its physical hw_serial counterpart is already owned by another live Deck, focus it (`P1-4`)
            let devices_now = list_adb_devices_detailed(true).unwrap_or_default();
            let target_hw = devices_now
                .iter()
                .find(|d| d.serial == target_serial)
                .map(|d| d.hw_serial.as_str())
                .unwrap_or("");
            if target_serial == hub.active_serial()
                || (!target_hw.is_empty() && target_hw == hub.active_hw_serial())
            {
                if let Ok(guard) = hub.overlay_proxy.lock()
                    && let Some(proxy) = guard.as_ref()
                {
                    let _ = proxy.send_event(crate::overlay_win::OverlayCmd::Attention);
                }
                let out = json!({
                    "ok": true,
                    "serial": target_serial,
                    "port": hub.port,
                    "spawned": false,
                    "focused": true,
                    "url": format!("http://127.0.0.1:{}", hub.port)
                })
                .to_string();
                return write_http_response(stream, 200, "application/json", out.as_bytes())
                    .map_err(|e| (500, e));
            }
            if let Some(owner) =
                find_other_live_deck_owner(target_serial, target_hw, &hub.instance_id)
            {
                focus_existing_live_deck(&owner);
                hub.push_log(
                    "info",
                    format!(
                        "Focused existing Live Deck window for {} on port {}",
                        owner.serial, owner.port
                    ),
                );
                let out = json!({
                    "ok": true,
                    "serial": owner.serial,
                    "port": owner.port,
                    "spawned": false,
                    "focused": true,
                    "url": format!("http://127.0.0.1:{}", owner.port)
                })
                .to_string();
                return write_http_response(stream, 200, "application/json", out.as_bytes())
                    .map_err(|e| (500, e));
            }

            let outcome = ensure_background_visual_deck_detailed(
                Some(target_serial),
                hub.privilege,
                0,
                true,
                None,
                true,
            )
            .map_err(|e| (502, e))?;
            hub.push_log(
                "info",
                format!(
                    "{} Live Deck for {} on port {}",
                    if outcome.spawned_by_caller {
                        "Opened independent"
                    } else {
                        "Focused existing"
                    },
                    target_serial,
                    outcome.port
                ),
            );
            if let Ok(devs) = list_adb_devices_detailed(true) {
                hub.broadcast_devices_update(&devs);
            }
            let out = json!({
                "ok": true,
                "serial": target_serial,
                "port": outcome.port,
                "spawned": outcome.spawned_by_caller,
                "focused": !outcome.spawned_by_caller,
                "url": format!("http://127.0.0.1:{}", outcome.port)
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/wifi/enable") => {
            let v: Value = if body_str.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(body_str)
                    .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?
            };
            let target_serial = match v
                .get("serial")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => {
                    validate_serial(s).map_err(|e| (400, e))?;
                    s.to_string()
                }
                None => hub.active_serial(),
            };
            let default_port = hub.prefs.lock().unwrap().wifi_port;
            let port = v
                .get("port")
                .and_then(|n| n.as_u64())
                .map(|n| u16::try_from(n).unwrap_or(0))
                .unwrap_or(default_port);
            if port == 0 {
                return Err((400, "Wi-Fi ADB port must be between 1 and 65535".into()));
            }
            let switch_to_wifi = v
                .get("switchToWifi")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);

            if hub.prefs.lock().unwrap().wifi_port != port {
                if let Ok(merged) = update_and_persist_prefs(&json!({ "wifiPort": port })) {
                    *hub.prefs.lock().unwrap() = merged;
                } else {
                    hub.prefs.lock().unwrap().wifi_port = port;
                }
            }

            hub.push_log(
                "info",
                format!("Enabling Wi-Fi ADB on {} (port {})...", target_serial, port),
            );
            let msg = crate::adb_ops::wifi_enable_and_connect(Some(&target_serial), port).map_err(
                |e| {
                    hub.push_log("error", format!("Wi-Fi ADB enable failed: {}", e));
                    (502, e)
                },
            )?;
            hub.push_log("info", msg.clone());

            let wifi_target = extract_wifi_target_from_message(&msg).or_else(|| {
                crate::adb_ops::get_device_wifi_ip(&target_serial)
                    .ok()
                    .map(|ip| format!("{}:{}", ip, port))
            });

            let mut switched = false;
            let mut switch_error: Option<String> = None;
            if switch_to_wifi && let Some(ref target) = wifi_target {
                match hub.switch_active_device(target) {
                    Ok(_) => switched = true,
                    Err(SwitchDeviceError::OwnedByOther { owner_port, .. }) => {
                        switch_error = Some(format!(
                            "Device {} is already open in another window (:{})",
                            target, owner_port
                        ));
                    }
                    Err(SwitchDeviceError::Failed(e)) => switch_error = Some(e),
                }
            }
            if let Ok(devs) = list_adb_devices_detailed(true) {
                hub.broadcast_devices_update(&devs);
            }

            let out = json!({
                "ok": true,
                "message": msg,
                "target": wifi_target,
                "port": port,
                "switched": switched,
                "switchError": switch_error
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/wifi/connect") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let host_port = v
                .get("hostPort")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        400,
                        "Missing `hostPort` (e.g. 192.168.1.5:5555)".to_string(),
                    )
                })?;
            let switch_to = v.get("switchTo").and_then(|b| b.as_bool()).unwrap_or(false);
            let msg = crate::adb_ops::wifi_connect(host_port).map_err(|e| {
                hub.push_log(
                    "error",
                    format!("Wi-Fi connect {} failed: {}", host_port, e),
                );
                (502, e)
            })?;
            hub.push_log("info", format!("Wi-Fi connected {}: {}", host_port, msg));

            let mut switched = false;
            let mut switch_error: Option<String> = None;
            if switch_to {
                match hub.switch_active_device(host_port) {
                    Ok(_) => switched = true,
                    Err(SwitchDeviceError::OwnedByOther { owner_port, .. }) => {
                        switch_error = Some(format!(
                            "Device {} is already open in another window (:{})",
                            host_port, owner_port
                        ));
                    }
                    Err(SwitchDeviceError::Failed(e)) => switch_error = Some(e),
                }
            }
            if let Ok(devs) = list_adb_devices_detailed(true) {
                hub.broadcast_devices_update(&devs);
            }
            let out = json!({
                "ok": true,
                "message": msg,
                "target": host_port,
                "switched": switched,
                "switchError": switch_error
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/wifi/pair") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let host_port = v
                .get("hostPort")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        400,
                        "Missing `hostPort` (e.g. 192.168.1.5:37123)".to_string(),
                    )
                })?;
            let code = v
                .get("code")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "Missing pairing `code`".to_string()))?;
            let msg = crate::adb_ops::wifi_pair(host_port, code).map_err(|e| {
                hub.push_log("error", format!("Wi-Fi pair {} failed: {}", host_port, e));
                (502, e)
            })?;
            hub.push_log("info", format!("Wi-Fi paired {}: {}", host_port, msg));
            let out = json!({ "ok": true, "message": msg }).to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/wifi/disconnect") => {
            let v: Value = if body_str.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(body_str)
                    .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?
            };
            let disconnect_all = v
                .get("disconnectAll")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            let host_port_opt = v
                .get("hostPort")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let (msg, target_label) = if disconnect_all {
                let m = crate::adb_ops::wifi_disconnect_all().map_err(|e| {
                    hub.push_log("error", format!("Wi-Fi disconnect all failed: {}", e));
                    (502, e)
                })?;
                (m, "all".to_string())
            } else if let Some(hp) = host_port_opt {
                let m = crate::adb_ops::wifi_disconnect_target(hp).map_err(|e| {
                    hub.push_log("error", format!("Wi-Fi disconnect {} failed: {}", hp, e));
                    (502, e)
                })?;
                (m, hp.to_string())
            } else {
                let active = hub.active_serial();
                if is_wireless_serial(&active) {
                    let m = crate::adb_ops::wifi_disconnect_target(&active).map_err(|e| {
                        hub.push_log(
                            "error",
                            format!("Wi-Fi disconnect {} failed: {}", active, e),
                        );
                        (502, e)
                    })?;
                    (m, active)
                } else {
                    return Err((
                        400,
                        "Active device is USB and no `hostPort` was provided. Enter a wireless `IP:Port` or pass `{\"disconnectAll\": true}`.".into(),
                    ));
                }
            };

            hub.push_log(
                "info",
                format!("Wi-Fi disconnect ({}): {}", target_label, msg),
            );
            if let Ok(devs) = list_adb_devices_detailed(true) {
                hub.broadcast_devices_update(&devs);
            }
            let out = json!({
                "ok": true,
                "target": target_label,
                "disconnectAll": disconnect_all,
                "message": msg
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/stream/quality") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let preset_opt = v.get("preset").and_then(|s| s.as_str());
            let max_edge_opt = v
                .get("maxEdge")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok());
            let bitrate_opt = v
                .get("bitrate")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok());
            let fps_opt = v
                .get("fps")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok());

            let cur_prefs = hub.prefs.lock().unwrap().clone();
            let (_preset, max_edge, bitrate, fps) = normalize_stream_quality(
                preset_opt,
                max_edge_opt,
                bitrate_opt,
                fps_opt,
                &cur_prefs,
            );

            // Validate & send to Android daemon FIRST; persist prefs ONLY after confirmed ok:true (`P1-7`)
            let serial = hub.active_serial();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;
            let raw = client
                .request(&format!(
                    "stream_config\t{}\t{}\t{}",
                    max_edge, bitrate, fps
                ))
                .map_err(|e| (502, e))?;
            let ack = check_agent_ok(&raw).map_err(|e| (502, e))?;

            let eff_max_edge = ack
                .get("maxEdge")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(max_edge);
            let eff_bitrate = ack
                .get("bitrate")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(bitrate);
            let eff_fps = ack
                .get("fps")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(fps);
            let eff_preset = classify_quality_preset(eff_max_edge, eff_bitrate, eff_fps);

            let patch = json!({
                "qualityPreset": eff_preset,
                "maxEdge": eff_max_edge,
                "bitrate": eff_bitrate,
                "fps": eff_fps
            });
            if let Ok(merged) = update_and_persist_prefs(&patch) {
                *hub.prefs.lock().unwrap() = merged;
            } else {
                let mut prefs = hub.prefs.lock().unwrap();
                prefs.quality_preset = eff_preset.clone();
                prefs.max_edge = eff_max_edge;
                prefs.bitrate = eff_bitrate;
                prefs.fps = eff_fps;
            }

            hub.push_log(
                "info",
                format!(
                    "Stream quality -> {} ({}px · {:.1} Mbps · {}fps)",
                    eff_preset,
                    eff_max_edge,
                    eff_bitrate as f64 / 1_000_000.0,
                    eff_fps
                ),
            );
            hub.broadcast_text(
                &json!({
                    "type": "stream_quality",
                    "preset": eff_preset,
                    "maxEdge": eff_max_edge,
                    "bitrate": eff_bitrate,
                    "fps": eff_fps
                })
                .to_string(),
            );

            let out = json!({
                "ok": true,
                "preset": eff_preset,
                "maxEdge": eff_max_edge,
                "bitrate": eff_bitrate,
                "fps": eff_fps
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/display/power") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            if !check_session_epoch_or_409(stream, hub, &v)? {
                return Ok(());
            }
            let mode = v
                .get("mode")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .unwrap_or("");
            if !matches!(mode, "off" | "on") {
                return Err((
                    400,
                    "Invalid display power `mode`; expected 'off' or 'on'".into(),
                ));
            }
            let serial = hub.active_serial();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;
            let raw = client
                .request(&format!("screen_power\t{}", mode))
                .map_err(|e| (502, e))?;
            let ack = check_agent_ok(&raw).map_err(|e| (502, e))?;

            let off = ack
                .get("screenPowerOff")
                .and_then(|b| b.as_bool())
                .unwrap_or(mode == "off");
            hub.screen_power_off.store(off, Ordering::SeqCst);
            hub.broadcast_text(&json!({ "type": "display_power", "off": off }).to_string());
            hub.push_log(
                "info",
                if off {
                    "Physical phone screen turned OFF (mirroring active)"
                } else {
                    "Physical phone screen turned ON"
                },
            );
            let out = json!({ "ok": true, "mode": mode, "off": off }).to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/display/rotate") => {
            let v: Value = if body_str.trim().is_empty() {
                json!({ "mode": "toggle" })
            } else {
                serde_json::from_str(body_str)
                    .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?
            };
            if !check_session_epoch_or_409(stream, hub, &v)? {
                return Ok(());
            }
            let mode = v
                .get("mode")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .unwrap_or("toggle");
            if !matches!(mode, "toggle" | "0" | "90" | "180" | "270" | "auto") {
                return Err((
                    400,
                    format!(
                        "Invalid rotate `mode` '{}'; expected toggle|0|90|180|270|auto",
                        mode
                    ),
                ));
            }
            let serial = hub.active_serial();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;
            let raw = client
                .request(&format!("rotate\t{}", mode))
                .map_err(|e| (502, e))?;
            check_agent_ok(&raw).map_err(|e| (502, e))?;
            hub.push_log("info", format!("Display rotate -> {}", mode));
            write_http_response(stream, 200, "application/json", raw.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/display/statusbar") => {
            let v: Value = if body_str.trim().is_empty() {
                json!({ "action": "expand" })
            } else {
                serde_json::from_str(body_str)
                    .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?
            };
            if !check_session_epoch_or_409(stream, hub, &v)? {
                return Ok(());
            }
            let action = v
                .get("action")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .unwrap_or("expand");
            if !matches!(
                action,
                "expand" | "collapse" | "notifications" | "quick-settings"
            ) {
                return Err((
                    400,
                    format!(
                        "Invalid statusbar `action` '{}'; expected expand|collapse|quick-settings",
                        action
                    ),
                ));
            }
            let serial = hub.active_serial();
            let msg = crate::adb_ops::sys_statusbar(Some(&serial), action).map_err(|e| (502, e))?;
            let out = json!({ "ok": true, "action": action, "message": msg }).to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("GET", "/api/prefs") => {
            let out = hub.prefs.lock().unwrap().to_json_response().to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/prefs") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let pin_override = v.get("pinned").and_then(|b| b.as_bool());
            let mut patch = serde_json::Map::new();
            if let Some(pinned) = pin_override {
                patch.insert("pinned".into(), json!(pinned));
            }
            if let Some(ms) = v.get("mouseShortcuts").and_then(|b| b.as_bool()) {
                patch.insert("mouseShortcuts".into(), json!(ms));
            }
            if let Some(wp) = v
                .get("wifiPort")
                .and_then(|n| n.as_u64())
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&p| p > 0)
            {
                patch.insert("wifiPort".into(), json!(wp));
            }
            let preset_opt = v.get("qualityPreset").and_then(|s| s.as_str());
            let max_edge_opt = v
                .get("maxEdge")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok());
            let bitrate_opt = v
                .get("bitrate")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok());
            let fps_opt = v
                .get("fps")
                .and_then(|n| n.as_u64())
                .and_then(|n| u32::try_from(n).ok());
            if preset_opt.is_some()
                || max_edge_opt.is_some()
                || bitrate_opt.is_some()
                || fps_opt.is_some()
            {
                let cur_prefs = hub.prefs.lock().unwrap().clone();
                let (preset, m, b, f) = normalize_stream_quality(
                    preset_opt,
                    max_edge_opt,
                    bitrate_opt,
                    fps_opt,
                    &cur_prefs,
                );
                patch.insert("qualityPreset".into(), json!(preset));
                patch.insert("maxEdge".into(), json!(m));
                patch.insert("bitrate".into(), json!(b));
                patch.insert("fps".into(), json!(f));
            }
            let updated = update_and_persist_prefs(&Value::Object(patch)).map_err(|e| (500, e))?;
            *hub.prefs.lock().unwrap() = updated.clone();
            if let Some(pinned) = pin_override
                && let Ok(guard) = hub.overlay_proxy.lock()
                && let Some(proxy) = guard.as_ref()
            {
                let _ = proxy.send_event(crate::overlay_win::OverlayCmd::SetPinned(pinned));
            }
            hub.broadcast_text(
                &json!({
                    "type": "prefs_update",
                    "pinned": updated.pinned,
                    "mouseShortcuts": updated.mouse_shortcuts,
                    "qualityPreset": updated.quality_preset,
                    "maxEdge": updated.max_edge,
                    "bitrate": updated.bitrate,
                    "fps": updated.fps,
                    "wifiPort": updated.wifi_port
                })
                .to_string(),
            );
            let out = updated.to_json_response().to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("GET", "/api/logs") => {
            let logs: Vec<Value> = hub.logs.lock().unwrap().iter().cloned().collect();
            let out = json!({ "ok": true, "logs": logs }).to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/control") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let mode = v
                .get("mode")
                .and_then(|s| s.as_str())
                .unwrap_or("agent")
                .to_string();
            if !matches!(mode.as_str(), "agent" | "user" | "handoff") {
                return Err((400, format!("Invalid control mode '{}'", mode)));
            }
            let reason = v
                .get("reason")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let since = if mode == "agent" { 0 } else { now_epoch_ms() };
            let owner_pid = if mode == "user" {
                std::process::id()
            } else {
                0
            };
            let new_state = ControlState {
                mode: mode.clone(),
                reason: reason.clone(),
                since_epoch_ms: since,
                owner_pid,
            };
            let serial = hub.active_serial();
            {
                let mut guard = hub.control.lock().unwrap();
                *guard = new_state.clone();
            }
            persist_control_gate_state(&serial, &new_state);

            let mut delivered_via: Vec<&str> = vec!["overlay"];
            if mode == "handoff" {
                // Raise/un-minimize/flash desktop overlay AND dual-deliver Android notification (`R2-P1-12`)
                if let Ok(guard) = hub.overlay_proxy.lock()
                    && let Some(proxy) = guard.as_ref()
                {
                    let _ = proxy.send_event(crate::overlay_win::OverlayCmd::Attention);
                }
                if crate::adb_ops::post_android_handoff_notification(&serial, &reason) {
                    delivered_via.push("android_notification");
                }
            } else if mode == "agent" {
                // Always clear any lingering Android handoff notification on resume (`R2-P1-13`)
                crate::adb_ops::cancel_android_handoff_notification(&serial);
            }

            let ws_msg = json!({
                "type": "control_state",
                "mode": mode,
                "reason": reason,
                "since_epoch_ms": since
            })
            .to_string();
            hub.broadcast_text(&ws_msg);

            let resp = json!({
                "ok": true,
                "serial": serial,
                "mode": mode,
                "reason": reason,
                "since_epoch_ms": since,
                "delivered_via": delivered_via
            })
            .to_string();
            write_http_response(stream, 200, "application/json", resp.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/telemetry") => {
            if let Ok(mut v) = serde_json::from_str::<Value>(body_str) {
                if v.get("type").and_then(|t| t.as_str()) == Some("display_power") {
                    let off = v.get("off").and_then(|b| b.as_bool()).unwrap_or(false);
                    hub.screen_power_off.store(off, Ordering::SeqCst);
                    hub.broadcast_text(&json!({ "type": "display_power", "off": off }).to_string());
                    hub.push_log(
                        "info",
                        if off {
                            "Physical phone screen turned OFF (via CLI/MCP)"
                        } else {
                            "Physical phone screen turned ON (via CLI/MCP)"
                        },
                    );
                } else {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("type".into(), json!("agent_action"));
                        obj.entry("actor".to_string())
                            .or_insert_with(|| json!("agent"));
                    }
                    hub.broadcast_text(&v.to_string());
                }
            }
            write_http_response(stream, 200, "application/json", br#"{"ok":true}"#)
                .map_err(|e| (500, e))
        }

        ("GET", "/api/xray") | ("POST", "/api/xray") => {
            if !body_str.trim().is_empty()
                && let Ok(v) = serde_json::from_str::<Value>(body_str)
                && !check_session_epoch_or_409(stream, hub, &v)?
            {
                return Ok(());
            }
            let t0 = Instant::now();
            let serial = hub.active_serial();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;
            // Use `snapshot_readonly` so Live Deck X-Ray NEVER resets agent @ref liveNodes or epoch!
            let raw = client
                .request("snapshot_readonly\t-1\t0")
                .map_err(|e| (502, e))?;
            check_agent_ok(&raw).map_err(|e| (502, e))?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let snap: RawSnapshot = serde_json::from_str(&raw)
                .map_err(|e| (502, format!("Snapshot JSON error: {}", e)))?;
            let compiled = compile_semantic_dom(&serial, &snap, &[], false);

            if snap.screen_w > 0 && snap.screen_h > 0 {
                hub.update_viewport_and_notify_overlay(
                    snap.screen_w as u32,
                    snap.screen_h as u32,
                    snap.rotation,
                );
            }

            let elements: Vec<_> = compiled.state.elements.values().cloned().collect();
            let scan_id = hub.next_xray_scan_id.fetch_add(1, Ordering::SeqCst) + 1;
            *hub.xray_state.lock().unwrap() = Some((scan_id, compiled.state));

            hub.broadcast_text(
                &json!({
                    "type": "agent_action",
                    "actor": "human",
                    "op": "xray_scan",
                    "latency_ms": rtt_ms,
                    "refs_count": elements.len(),
                    "screenW": snap.screen_w,
                    "screenH": snap.screen_h,
                    "rotation": snap.rotation,
                    "scan_id": scan_id,
                    "label": format!("X-Ray Inspect ({} elements)", elements.len())
                })
                .to_string(),
            );

            let out = json!({
                "ok": true,
                "scan_id": scan_id,
                "latency_ms": rtt_ms,
                "screenW": snap.screen_w,
                "screenH": snap.screen_h,
                "rotation": snap.rotation,
                "epoch": snap.epoch,
                "trunc": snap.trunc,
                "elements": elements
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/act") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            if !check_session_epoch_or_409(stream, hub, &v)? {
                return Ok(());
            }
            let ref_id = v.get("ref_id").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
            let req_scan_id = v.get("scan_id").and_then(|n| n.as_u64());
            let label = v
                .get("label")
                .and_then(|s| s.as_str())
                .unwrap_or("X-Ray tap")
                .to_string();

            let el = {
                let guard = hub.xray_state.lock().unwrap();
                let Some((cur_scan_id, state)) = guard.as_ref() else {
                    return write_http_response(
                        stream,
                        409,
                        "application/json",
                        br#"{"ok":false,"code":"STALE_XRAY","error":"X-Ray snapshot expired or not scanned; rescan."}"#,
                    )
                    .map_err(|e| (500, e));
                };
                if let Some(got_id) = req_scan_id
                    && got_id != *cur_scan_id
                {
                    return write_http_response(
                        stream,
                        409,
                        "application/json",
                        br#"{"ok":false,"code":"STALE_XRAY","error":"Stale X-Ray scan_id; rescan."}"#,
                    )
                    .map_err(|e| (500, e));
                }
                let Some(found) = state.elements.get(&ref_id) else {
                    return Err((404, format!("X-Ray ref @{} not found; rescan.", ref_id)));
                };
                found.clone()
            };

            let _input_guard = hub.input_lock.lock().unwrap();
            let serial = hub.active_serial();
            let t0 = Instant::now();
            let res_str = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                cdp::click_css_selector_in_target(&serial, sock, el.target_id.as_deref(), sel)
                    .map_err(|e| (502, e))?
            } else {
                let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                    .map_err(|e| (502, e))?;
                let raw = client
                    .request(&format!("tap\t{}\t{}", el.center[0], el.center[1]))
                    .map_err(|e| (502, e))?;
                check_agent_ok(&raw).map_err(|e| (502, e))?;
                raw
            };
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            hub.broadcast_text(
                &json!({
                    "type": "agent_action",
                    "actor": "human",
                    "op": "xray_tap",
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": label,
                    "latency_ms": rtt_ms
                })
                .to_string(),
            );

            write_http_response(stream, 200, "application/json", res_str.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/input") | ("POST", "/api/human-input") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            if !check_session_epoch_or_409(stream, hub, &v)? {
                return Ok(());
            }
            let op = v.get("op").and_then(|s| s.as_str()).unwrap_or("");
            // Serialize all device input injections per hub so concurrent HTTP workers never
            // reorder touch down/move/up or fast keystrokes (`R2-P1-07`)
            let _input_guard = hub.input_lock.lock().unwrap();
            if !check_session_epoch_or_409(stream, hub, &v)? {
                return Ok(());
            }
            let serial = hub.active_serial();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;

            let resp = match op {
                "tap" => {
                    let (x, y) = parse_xy(&v, "x", "y")?;
                    let r = client
                        .request(&format!("tap\t{:.1}\t{:.1}", x, y))
                        .map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    r
                }
                "swipe" => {
                    let (x1, y1) = parse_xy(&v, "x1", "y1")?;
                    let (x2, y2) = parse_xy(&v, "x2", "y2")?;
                    let ms = v
                        .get("ms")
                        .and_then(|n| n.as_u64())
                        .unwrap_or(260)
                        .clamp(30, 5000);
                    let r = client
                        .request_with_timeout(
                            &format!("swipe\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{}", x1, y1, x2, y2, ms),
                            ms + 3000,
                        )
                        .map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    r
                }
                "long_press" => {
                    let (x, y) = parse_xy(&v, "x", "y")?;
                    let ms = v
                        .get("ms")
                        .and_then(|n| n.as_u64())
                        .unwrap_or(600)
                        .clamp(100, 5000);
                    let r = client
                        .request_with_timeout(
                            &format!("long_press\t{:.1}\t{:.1}\t{}", x, y, ms),
                            ms + 3000,
                        )
                        .map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    r
                }
                "touch" => {
                    let action = v.get("action").and_then(|s| s.as_str()).unwrap_or("");
                    if !matches!(action, "down" | "move" | "up" | "cancel") {
                        return Err((
                            400,
                            format!(
                                "Invalid touch action '{}'; expected down|move|up|cancel",
                                action
                            ),
                        ));
                    }
                    let (x, y) = parse_xy(&v, "x", "y")?;
                    let r = client
                        .request(&format!("touch\t{}\t{:.1}\t{:.1}", action, x, y))
                        .map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    r
                }
                "key" => {
                    let kc = v
                        .get("keycode")
                        .and_then(|n| n.as_i64())
                        .ok_or((400, "Missing integer `keycode`".to_string()))?;
                    if !(0..=1000).contains(&kc) {
                        return Err((400, format!("Out-of-range keycode {}", kc)));
                    }
                    let r = client
                        .request(&format!("key\t{}", kc))
                        .map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    r
                }
                "text" => {
                    let b64 = if let Some(raw_b64) = v.get("b64").and_then(|s| s.as_str()) {
                        if raw_b64.is_empty() || raw_b64.len() > 24 * 1024 {
                            return Err((400, "Invalid base64 text payload length".into()));
                        }
                        if !raw_b64.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='
                        }) {
                            return Err((400, "Invalid base64 characters in `b64`".into()));
                        }
                        raw_b64.to_string()
                    } else if let Some(txt) = v.get("text").and_then(|s| s.as_str()) {
                        if txt.is_empty() || txt.len() > 16 * 1024 {
                            return Err((400, "Invalid text payload length".into()));
                        }
                        base64_encode(txt.as_bytes())
                    } else {
                        return Err((400, "Missing `text` or `b64` field".into()));
                    };

                    let r = client
                        .request(&format!("text\t{}", b64))
                        .map_err(|e| (502, e))?;
                    match check_agent_ok(&r) {
                        Ok(_) => r,
                        Err(e) if e.contains("Unknown command") => {
                            let r1 = client
                                .request(&format!("clip_set\t{}", b64))
                                .map_err(|err| (502, err))?;
                            check_agent_ok(&r1).map_err(|err| (502, err))?;
                            let r2 = client.request("key\t279").map_err(|err| (502, err))?;
                            check_agent_ok(&r2).map_err(|err| (502, err))?;
                            r2
                        }
                        Err(e) => return Err((502, e)),
                    }
                }
                "wake" => {
                    if hub.screen_power_off.load(Ordering::SeqCst)
                        && let Ok(sp_raw) = client.request("screen_power\ton")
                        && check_agent_ok(&sp_raw).is_ok()
                    {
                        hub.screen_power_off.store(false, Ordering::SeqCst);
                        hub.broadcast_text(
                            &json!({ "type": "display_power", "off": false }).to_string(),
                        );
                    }
                    let r = client.request("wake").map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    r
                }
                _ => {
                    return Err((400, format!("Unsupported input op '{}'", op)));
                }
            };

            write_http_response(stream, 200, "application/json", resp.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/shutdown") => {
            let user_dismissed = serde_json::from_str::<Value>(body_str)
                .ok()
                .and_then(|v| v.get("user_dismissed").and_then(|b| b.as_bool()))
                .unwrap_or(false);
            // Run serialized cleanup FIRST (screen restore + gate release + discovery removal),
            // emit HTTP 200 AFTER cleanup finishes, THEN trigger Tao exit (`P1-2`)!
            hub.graceful_shutdown(user_dismissed);
            let _ = write_http_response(
                stream,
                200,
                "application/json",
                br#"{"ok":true,"stopped":true}"#,
            );
            if let Ok(guard) = hub.overlay_proxy.lock()
                && let Some(proxy) = guard.as_ref()
            {
                let cmd = if user_dismissed {
                    crate::overlay_win::OverlayCmd::Close
                } else {
                    crate::overlay_win::OverlayCmd::Shutdown
                };
                let _ = proxy.send_event(cmd);
            }
            Ok(())
        }

        _ => Err((404, "Not Found".into())),
    }
}

fn parse_xy(v: &Value, xk: &str, yk: &str) -> Result<(f64, f64), (u16, String)> {
    let x = v
        .get(xk)
        .and_then(|n| n.as_f64())
        .ok_or_else(|| (400, format!("Missing numeric `{}`", xk)))?;
    let y = v
        .get(yk)
        .and_then(|n| n.as_f64())
        .ok_or_else(|| (400, format!("Missing numeric `{}`", yk)))?;
    if !x.is_finite() || !y.is_finite() {
        return Err((400, "Non-finite coordinate".into()));
    }
    Ok((x, y))
}

fn serve_websocket_client(
    mut ws_stream: TcpStream,
    hub: Arc<LiveHub>,
    sec_key: &str,
) -> Result<(), String> {
    let accept = compute_ws_accept(sec_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    ws_stream
        .write_all(handshake.as_bytes())
        .and_then(|_| ws_stream.flush())
        .map_err(|e| e.to_string())?;
    ws_stream.set_read_timeout(None).ok();
    ws_stream
        .set_write_timeout(Some(Duration::from_millis(2500)))
        .ok();

    let ws_reader_sock = ws_stream.try_clone().map_err(|e| e.to_string())?;
    let ws_shutdown_sock = ws_stream.try_clone().map_err(|e| e.to_string())?;
    let client_id = hub.next_client_id.fetch_add(1, Ordering::Relaxed);
    let client = Arc::new(WsClientHandle {
        id: client_id,
        queue: Mutex::new(ClientQueue::new()),
        cv: Condvar::new(),
        stream_shutdown: ws_shutdown_sock,
    });

    // Enqueue initial device info + authoritative control/connection/power/prefs state before registering for stream frames
    let init_serial = hub.active_serial();
    let init_conn_state = hub.current_conn_state();
    let init_session_epoch = hub.current_session_epoch();
    if init_conn_state == "connected"
        && let Ok(mut dclient) = DaemonClient::connect_or_spawn(Some(&init_serial), hub.privilege)
        && let Ok(info_str) = dclient.request("info")
        && let Ok(mut v) = serde_json::from_str::<Value>(&info_str)
    {
        if let Some(off) = v.get("screenPowerOff").and_then(|b| b.as_bool()) {
            hub.screen_power_off.store(off, Ordering::SeqCst);
        }
        if let Some(obj) = v.as_object_mut() {
            obj.insert("type".into(), json!("device_info"));
            obj.insert("serial".into(), json!(init_serial));
            obj.insert("transport".into(), json!(infer_transport(&init_serial)));
            obj.insert("hwSerial".into(), json!(hub.active_hw_serial()));
            obj.insert("connState".into(), json!(init_conn_state));
            obj.insert("sessionEpoch".into(), json!(init_session_epoch));
            obj.entry("androidVersion".to_string())
                .or_insert_with(|| json!(hub.active_android_version()));
            obj.entry("screenPowerOff".to_string())
                .or_insert_with(|| json!(hub.screen_power_off.load(Ordering::SeqCst)));
        }
        if let (Some(w), Some(h)) = (
            v.get("screenW").and_then(|n| n.as_u64()),
            v.get("screenH").and_then(|n| n.as_u64()),
        ) {
            let rot = v.get("rotation").and_then(|n| n.as_i64()).unwrap_or(0) as i32;
            hub.update_viewport_and_notify_overlay(w as u32, h as u32, rot);
        }
        client.push_control(encode_ws_frame(0x81, v.to_string().as_bytes()));
    } else {
        let (pw, ph, rot) = *hub.viewport.lock().unwrap();
        let fallback_info = json!({
            "type": "device_info",
            "serial": init_serial,
            "model": hub.active_model(),
            "rom": hub.active_rom(),
            "androidVersion": hub.active_android_version(),
            "transport": infer_transport(&init_serial),
            "hwSerial": hub.active_hw_serial(),
            "connState": init_conn_state,
            "sessionEpoch": init_session_epoch,
            "screenPowerOff": hub.screen_power_off.load(Ordering::SeqCst),
            "screenW": pw,
            "screenH": ph,
            "rotation": rot
        })
        .to_string();
        client.push_control(encode_ws_frame(0x81, fallback_info.as_bytes()));
    }

    {
        let st = hub.control.lock().unwrap().clone();
        let ctrl_msg = json!({
            "type": "control_state",
            "mode": st.mode,
            "reason": st.reason,
            "since_epoch_ms": st.since_epoch_ms
        })
        .to_string();
        client.push_control(encode_ws_frame(0x81, ctrl_msg.as_bytes()));
    }
    {
        let conn_msg = json!({
            "type": "connection_state",
            "state": init_conn_state,
            "serial": init_serial,
            "sessionEpoch": init_session_epoch,
            "message": if init_conn_state == "waiting_for_device" {
                "Device disconnected — waiting to reconnect..."
            } else if init_conn_state == "reconnecting" {
                "Reconnecting stream..."
            } else {
                ""
            }
        })
        .to_string();
        client.push_control(encode_ws_frame(0x81, conn_msg.as_bytes()));
    }
    {
        let power_msg = json!({
            "type": "display_power",
            "off": hub.screen_power_off.load(Ordering::SeqCst)
        })
        .to_string();
        client.push_control(encode_ws_frame(0x81, power_msg.as_bytes()));
    }
    {
        let p = hub.prefs.lock().unwrap().clone();
        let prefs_msg = json!({
            "type": "prefs_update",
            "pinned": p.pinned,
            "mouseShortcuts": p.mouse_shortcuts,
            "qualityPreset": p.quality_preset,
            "maxEdge": p.max_edge,
            "bitrate": p.bitrate,
            "fps": p.fps,
            "wifiPort": p.wifi_port
        })
        .to_string();
        client.push_control(encode_ws_frame(0x81, prefs_msg.as_bytes()));
    }

    // Atomically register subscriber + hydrate full GOP or launch shared video pump under ONE lock
    hub.register_ws_client(Arc::clone(&client));
    struct WsSessionGuard {
        hub: Arc<LiveHub>,
        client: Arc<WsClientHandle>,
    }
    impl Drop for WsSessionGuard {
        fn drop(&mut self) {
            self.client.close();
            self.hub.remove_ws_client(self.client.id);
        }
    }
    let _session_guard = WsSessionGuard {
        hub: Arc::clone(&hub),
        client: Arc::clone(&client),
    };

    // Dedicated non-blocking single-ordered writer thread for this client
    let writer_client = Arc::clone(&client);
    let writer_handle = thread::spawn(move || {
        let mut sock = ws_stream;
        loop {
            let next_frame: Option<Vec<u8>> = {
                let mut q = writer_client.queue.lock().unwrap();
                while !q.closed && q.items.is_empty() {
                    q = writer_client.cv.wait(q).unwrap();
                }
                if let Some(frame) = q.pop_next() {
                    Some(frame)
                } else if q.closed {
                    None
                } else {
                    continue;
                }
            };

            let Some(frame) = next_frame else {
                let close_frame = encode_ws_frame(0x88, &[]);
                let _ = sock.write_all(&close_frame);
                let _ = sock.flush();
                let _ = sock.shutdown(Shutdown::Both);
                break;
            };

            if sock.write_all(&frame).and_then(|_| sock.flush()).is_err() {
                writer_client.close();
                break;
            }
        }
    });

    // Client WS frame reader (handles Text commands `request_idr` / `viewer_visibility`, Ping, Close)
    let mut r = ws_reader_sock;
    loop {
        match read_client_ws_frame(&mut r, MAX_WS_CLIENT_FRAME_BYTES) {
            Ok((0x8, _)) | Err(_) => {
                client.close();
                break;
            }
            Ok((0x9, ping_payload)) => {
                client.push_control(encode_ws_frame(0x8A, &ping_payload));
            }
            Ok((0x1, text_bytes)) => {
                if let Ok(v) = serde_json::from_slice::<Value>(&text_bytes) {
                    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "request_idr" => hub.request_upstream_idr(),
                        "viewer_visibility" => {
                            if let Some(vis) = v.get("visible").and_then(|b| b.as_bool()) {
                                hub.set_client_visibility(client.id, vis);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(_) => {}
        }
    }

    let _ = writer_handle.join();
    Ok(())
}

/// Spawns ONE shared upstream ADB video pump pinned to `my_epoch`, tearing down atomically
/// under `hub.stream` so reconnecting or newly visible viewers can NEVER be stranded (`R2-P1-04`).
fn spawn_shared_video_pump(hub: &Arc<LiveHub>, my_epoch: u64) {
    let pump_hub = Arc::clone(hub);
    thread::spawn(move || {
        let (pump_serial, pump_session_epoch, err_reason) =
            run_shared_video_pump_inner(&pump_hub, my_epoch);

        enum PumpExitAction {
            None,
            Restart(u64),
            BroadcastStreamError(String, String),
            EnterWaitingForDevice(String),
        }

        let action = {
            let mut st = pump_hub.stream.lock().unwrap();
            if st.pump_epoch != my_epoch {
                return;
            }
            st.pump_running = false;
            st.stop_upstream_socket();
            st.reset_gop_cache();

            if pump_hub.shutdown_flag.load(Ordering::SeqCst) {
                PumpExitAction::None
            } else if st.paused_for_visibility || st.visible_client_count() == 0 {
                // Clean pause for minimized/hidden/zero viewers: keep hidden WS clients open!
                PumpExitAction::None
            } else if let Some((err_code, err_msg)) = err_reason {
                // Keep WS viewers connected so hot-plug auto-recovery & device switcher work seamlessly!
                if matches!(
                    err_code.as_str(),
                    "CAPTURE_FAILED" | "STREAM_ERROR" | "INVALID_HEADER"
                ) {
                    PumpExitAction::BroadcastStreamError(err_code, err_msg)
                } else {
                    PumpExitAction::EnterWaitingForDevice(err_msg)
                }
            } else if pump_hub.current_conn_state() == "connected"
                && pump_hub.current_session_epoch() == pump_session_epoch
            {
                // Intentional stop overlapped with a viewer becoming visible: immediately restart pump!
                st.pump_running = true;
                st.pump_epoch = st.pump_epoch.wrapping_add(1);
                PumpExitAction::Restart(st.pump_epoch)
            } else {
                PumpExitAction::None
            }
        };

        match action {
            PumpExitAction::None => {}
            PumpExitAction::Restart(next_epoch) => {
                spawn_shared_video_pump(&pump_hub, next_epoch);
            }
            PumpExitAction::BroadcastStreamError(err_code, err_msg) => {
                pump_hub.push_log("error", format!("Stream error ({}): {}", err_code, err_msg));
                let payload = json!({
                    "type": "stream_error",
                    "error": err_code,
                    "message": err_msg
                })
                .to_string();
                pump_hub.broadcast_text(&payload);
            }
            PumpExitAction::EnterWaitingForDevice(err_msg) => {
                pump_hub.enter_waiting_for_device(
                    &pump_serial,
                    pump_session_epoch,
                    "unplugged",
                    &err_msg,
                );
            }
        }
    });
}

fn connect_upstream_video_socket(hub: &LiveHub, serial: &str) -> Result<TcpStream, String> {
    let cached_port = *hub.video_fwd_port.lock().unwrap();
    if cached_port > 0
        && let Ok(sock) = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], cached_port)),
            Duration::from_millis(2000),
        )
    {
        return Ok(sock);
    }
    let fresh_port = ensure_video_forward_port(serial)?;
    *hub.video_fwd_port.lock().unwrap() = fresh_port;
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], fresh_port)),
        Duration::from_millis(2000),
    )
    .map_err(|e| format!("Video stream connect failed on :{}: {}", fresh_port, e))
}

fn run_shared_video_pump_inner(
    hub: &LiveHub,
    my_epoch: u64,
) -> (String, u64, Option<(String, String)>) {
    let pump_session_epoch = hub.current_session_epoch();
    let pump_serial = hub.active_serial();
    let mut video_sock = match connect_upstream_video_socket(hub, &pump_serial) {
        Ok(s) => s,
        Err(e) => {
            return (
                pump_serial,
                pump_session_epoch,
                Some(("CONNECT_FAILED".into(), e)),
            );
        }
    };
    video_sock.set_nodelay(true).ok();
    video_sock
        .set_read_timeout(Some(Duration::from_millis(4500)))
        .ok();
    video_sock
        .set_write_timeout(Some(Duration::from_millis(2000)))
        .ok();

    if let Ok(writer_clone) = video_sock.try_clone() {
        let mut st = hub.stream.lock().unwrap();
        if st.pump_epoch != my_epoch || st.paused_for_visibility || st.visible_client_count() == 0 {
            let _ = video_sock.shutdown(Shutdown::Both);
            return (pump_serial, pump_session_epoch, None);
        }
        st.upstream_writer = Some(writer_clone);
    }

    // Authenticate upstream ADB video socket if daemon auth token is active (TECH-P0-02)
    if let Some(tok) = daemon_auth_token(&pump_serial)
        && let Err(e) = video_sock
            .write_all(format!("auth {}\n", tok).as_bytes())
            .and_then(|_| video_sock.flush())
    {
        return (
            pump_serial,
            pump_session_epoch,
            Some(("AUTH_WRITE_FAILED".into(), e.to_string())),
        );
    }

    let mut vid_reader = BufReader::with_capacity(64 * 1024, video_sock);
    let mut hdr_line = String::new();
    match read_bounded_line(&mut vid_reader, &mut hdr_line, MAX_HTTP_HEADER_BYTES) {
        Ok(0) => {
            return (
                pump_serial,
                pump_session_epoch,
                Some((
                    "VIDEO_EOF".into(),
                    "Device closed video socket before sending stream header".into(),
                )),
            );
        }
        Err(e) => {
            return (
                pump_serial,
                pump_session_epoch,
                Some((
                    "VIDEO_HEADER_ERROR".into(),
                    format!("Failed reading video header: {}", e),
                )),
            );
        }
        Ok(_) => {}
    }

    // Once header arrives, remove read timeout because ScreenStreamer emits 0fps on static screens!
    let _ = vid_reader.get_ref().set_read_timeout(None);

    let Ok(mut hdr_v) = serde_json::from_str::<Value>(hdr_line.trim()) else {
        return (
            pump_serial,
            pump_session_epoch,
            Some((
                "INVALID_HEADER".into(),
                format!("Malformed stream header: {}", hdr_line.trim()),
            )),
        );
    };

    if let Some(err_code) = hdr_v.get("error").and_then(|v| v.as_str()) {
        let msg = hdr_v
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Screen capture failed on device")
            .to_string();
        return (
            pump_serial,
            pump_session_epoch,
            Some((err_code.to_string(), msg)),
        );
    }

    let mut cur_gen = extract_stream_gen(&hdr_v, 1);
    apply_stream_metadata(hub, &mut hdr_v, "stream_init", cur_gen);
    let init_str = hdr_v.to_string();
    {
        let mut st = hub.stream.lock().unwrap();
        if st.pump_epoch != my_epoch {
            return (pump_serial, pump_session_epoch, None);
        }
        st.latest_stream_init = Some((cur_gen, init_str.clone()));
        st.latest_gop.clear();
        st.gop_complete = false;
        let frame = encode_ws_frame(0x81, init_str.as_bytes());
        for c in &st.clients {
            c.push_stream_config(cur_gen, frame.clone());
        }
    }

    let mut chunk_hdr = [0u8; 5];
    let mut payload_buf: Vec<u8> = Vec::with_capacity(128 * 1024);

    loop {
        if hub.shutdown_flag.load(Ordering::SeqCst) {
            return (pump_serial, pump_session_epoch, None);
        }
        {
            let st = hub.stream.lock().unwrap();
            if st.pump_epoch != my_epoch
                || st.paused_for_visibility
                || st.visible_client_count() == 0
            {
                return (pump_serial, pump_session_epoch, None);
            }
        }
        if let Err(e) = vid_reader.read_exact(&mut chunk_hdr) {
            let st = hub.stream.lock().unwrap();
            if st.pump_epoch != my_epoch
                || st.paused_for_visibility
                || st.visible_client_count() == 0
            {
                return (pump_serial, pump_session_epoch, None);
            }
            return (
                pump_serial,
                pump_session_epoch,
                Some(("VIDEO_EOF".into(), format!("Video stream closed: {}", e))),
            );
        }
        let pkt_type = chunk_hdr[0];
        let payload_len =
            u32::from_be_bytes([chunk_hdr[1], chunk_hdr[2], chunk_hdr[3], chunk_hdr[4]]) as usize;
        if payload_len == 0 || payload_len > 8 * 1024 * 1024 {
            return (
                pump_serial,
                pump_session_epoch,
                Some((
                    "INVALID_FRAME_LEN".into(),
                    format!("Invalid video packet length {}", payload_len),
                )),
            );
        }
        payload_buf.resize(payload_len, 0);
        if let Err(e) = vid_reader.read_exact(&mut payload_buf) {
            let st = hub.stream.lock().unwrap();
            if st.pump_epoch != my_epoch
                || st.paused_for_visibility
                || st.visible_client_count() == 0
            {
                return (pump_serial, pump_session_epoch, None);
            }
            return (
                pump_serial,
                pump_session_epoch,
                Some(("VIDEO_EOF".into(), format!("Video frame truncated: {}", e))),
            );
        }

        match pkt_type {
            // 0 = Delta H.264, 1 = Keyframe H.264 (Android payload = [pts_us: u64 BE, annex_b...])
            // WS binary wire format: [type: u8 (0|1), gen: u16 BE (2 bytes), pts_us: u64 BE (8 bytes), annex_b...]
            0 | 1 => {
                let is_key = pkt_type == 1;
                let ws_bin = Arc::new(encode_ws_video_frame(pkt_type, cur_gen, &payload_buf));
                let mut st = hub.stream.lock().unwrap();
                if st.pump_epoch != my_epoch {
                    return (pump_serial, pump_session_epoch, None);
                }
                if is_key {
                    st.latest_gop.clear();
                    st.latest_gop.push_back((true, Arc::clone(&ws_bin)));
                    st.gop_complete = true;
                } else if st.gop_complete {
                    if st.latest_gop.len() < MAX_CACHED_GOP_FRAMES {
                        st.latest_gop.push_back((false, Arc::clone(&ws_bin)));
                    } else {
                        st.gop_complete = false;
                        st.latest_gop.clear();
                    }
                }
                for c in &st.clients {
                    c.push_video(cur_gen, is_key, &ws_bin);
                }
            }
            // 2 = In-band stream_config JSON (orientation / display / quality change!)
            2 => {
                if let Ok(mut cfg_v) = serde_json::from_slice::<Value>(&payload_buf) {
                    cur_gen = extract_stream_gen(&cfg_v, cur_gen.wrapping_add(1).max(1));
                    apply_stream_metadata(hub, &mut cfg_v, "stream_config", cur_gen);
                    if let (Some(m), Some(b), Some(f)) = (
                        cfg_v
                            .get("maxEdge")
                            .and_then(|n| n.as_u64())
                            .and_then(|n| u32::try_from(n).ok()),
                        cfg_v
                            .get("bitrate")
                            .and_then(|n| n.as_u64())
                            .and_then(|n| u32::try_from(n).ok()),
                        cfg_v
                            .get("fps")
                            .and_then(|n| n.as_u64())
                            .and_then(|n| u32::try_from(n).ok()),
                    ) {
                        let mut prefs = hub.prefs.lock().unwrap();
                        prefs.max_edge = m;
                        prefs.bitrate = b;
                        prefs.fps = f;
                        prefs.quality_preset = classify_quality_preset(m, b, f);
                    }
                    let cfg_str = cfg_v.to_string();
                    let mut init_copy = cfg_v;
                    if let Some(obj) = init_copy.as_object_mut() {
                        obj.insert("type".into(), json!("stream_init"));
                    }
                    let mut st = hub.stream.lock().unwrap();
                    if st.pump_epoch != my_epoch {
                        return (pump_serial, pump_session_epoch, None);
                    }
                    st.latest_stream_init = Some((cur_gen, init_copy.to_string()));
                    st.latest_gop.clear();
                    st.gop_complete = false;
                    let frame = encode_ws_frame(0x81, cfg_str.as_bytes());
                    for c in &st.clients {
                        c.push_stream_config(cur_gen, frame.clone());
                    }
                }
            }
            // 3 = In-band stream_error JSON (continues live stream if `rolledBack == true` per `P1-7`!)
            3 => {
                if let Ok(mut err_v) = serde_json::from_slice::<Value>(&payload_buf) {
                    if let Some(obj) = err_v.as_object_mut() {
                        obj.insert("type".into(), json!("stream_error"));
                    }
                    let err_code = err_v
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("STREAM_ERROR")
                        .to_string();
                    let err_msg = err_v
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Device reported stream error")
                        .to_string();
                    let rolled_back = err_v
                        .get("rolledBack")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if rolled_back {
                        if let (Some(m), Some(b), Some(f)) = (
                            err_v
                                .get("maxEdge")
                                .and_then(|n| n.as_u64())
                                .and_then(|n| u32::try_from(n).ok()),
                            err_v
                                .get("bitrate")
                                .and_then(|n| n.as_u64())
                                .and_then(|n| u32::try_from(n).ok()),
                            err_v
                                .get("fps")
                                .and_then(|n| n.as_u64())
                                .and_then(|n| u32::try_from(n).ok()),
                        ) {
                            let preset = classify_quality_preset(m, b, f);
                            let patch = json!({
                                "qualityPreset": preset,
                                "maxEdge": m,
                                "bitrate": b,
                                "fps": f
                            });
                            if let Ok(merged) = update_and_persist_prefs(&patch) {
                                *hub.prefs.lock().unwrap() = merged;
                            }
                            hub.broadcast_text(
                                &json!({
                                    "type": "stream_quality",
                                    "preset": preset,
                                    "maxEdge": m,
                                    "bitrate": b,
                                    "fps": f
                                })
                                .to_string(),
                            );
                        }
                        hub.push_log(
                            "warn",
                            format!("Quality rolled back ({}): {}", err_code, err_msg),
                        );
                        hub.broadcast_text(&err_v.to_string());
                        continue;
                    }
                    hub.broadcast_text(&err_v.to_string());
                    return (pump_serial, pump_session_epoch, Some((err_code, err_msg)));
                }
            }
            other => {
                return (
                    pump_serial,
                    pump_session_epoch,
                    Some((
                        "UNKNOWN_PACKET".into(),
                        format!("Unknown video packet type {}", other),
                    )),
                );
            }
        }
    }
}

fn extract_stream_gen(v: &Value, fallback: u16) -> u16 {
    v.get("gen")
        .and_then(|n| n.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&g| g > 0)
        .unwrap_or(fallback)
}

fn apply_stream_metadata(hub: &LiveHub, v: &mut Value, msg_type: &str, stream_gen: u16) {
    if let Some(obj) = v.as_object_mut() {
        obj.insert("type".into(), json!(msg_type));
        obj.insert("gen".into(), json!(stream_gen));
        obj.insert("sessionEpoch".into(), json!(hub.current_session_epoch()));
    }
    let phys_w = v
        .get("physW")
        .or_else(|| v.get("w"))
        .and_then(|n| n.as_u64())
        .unwrap_or(0) as u32;
    let phys_h = v
        .get("physH")
        .or_else(|| v.get("h"))
        .and_then(|n| n.as_u64())
        .unwrap_or(0) as u32;
    let rotation = v.get("rotation").and_then(|n| n.as_i64()).unwrap_or(0) as i32;
    if phys_w > 0 && phys_h > 0 {
        hub.update_viewport_and_notify_overlay(phys_w, phys_h, rotation);
    }
}

fn encode_ws_frame(first_byte: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(10 + len);
    out.push(first_byte);
    if len <= 125 {
        out.push(len as u8);
    } else if len <= 65535 {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

/// Encodes a binary WS video frame with generation header:
/// `[pkt_type: u8, gen: u16 BE, pts_us: u64 BE, annex_b...]` (`R2-P1-03`).
fn encode_ws_video_frame(pkt_type: u8, stream_gen: u16, payload: &[u8]) -> Vec<u8> {
    let len = 3 + payload.len();
    let mut out = Vec::with_capacity(10 + len);
    out.push(0x82);
    if len <= 125 {
        out.push(len as u8);
    } else if len <= 65535 {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.push(pkt_type);
    out.extend_from_slice(&stream_gen.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_client_ws_frame<R: Read>(
    stream: &mut R,
    max_frame_bytes: usize,
) -> Result<(u8, Vec<u8>), String> {
    let mut hdr = [0u8; 2];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("WS header read error: {}", e))?;
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let len: usize = match hdr[1] & 0x7F {
        126 => {
            let mut ext = [0u8; 2];
            stream
                .read_exact(&mut ext)
                .map_err(|e| format!("WS ext16 read error: {}", e))?;
            u16::from_be_bytes(ext) as usize
        }
        127 => {
            let mut ext = [0u8; 8];
            stream
                .read_exact(&mut ext)
                .map_err(|e| format!("WS ext64 read error: {}", e))?;
            let raw_len = u64::from_be_bytes(ext);
            if raw_len > max_frame_bytes as u64 {
                return Err(format!("Oversized WS frame ({} bytes)", raw_len));
            }
            raw_len as usize
        }
        n => n as usize,
    };
    if len > max_frame_bytes {
        return Err(format!(
            "Oversized WS frame ({} > {} bytes)",
            len, max_frame_bytes
        ));
    }
    let mut mask_key = [0u8; 4];
    if masked {
        stream
            .read_exact(&mut mask_key)
            .map_err(|e| format!("WS mask read error: {}", e))?;
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        stream
            .read_exact(&mut payload)
            .map_err(|e| format!("WS payload read error: {}", e))?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask_key[i & 3];
            }
        }
    }
    Ok((opcode, payload))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let hdr = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        status,
        reason,
        content_type,
        body.len()
    );
    stream
        .write_all(hdr.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|e| e.to_string())
}

fn parse_http_client_response(raw: &str) -> Result<String, String> {
    let Some((head, body)) = raw.split_once("\r\n\r\n") else {
        return Err("Malformed HTTP response".into());
    };
    let status_line = head.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if (200..300).contains(&code) {
        Ok(body.to_string())
    } else {
        Err(format!("HTTP {}: {}", code, body.trim()))
    }
}

fn tiny_http_get_auth(
    port: u16,
    path: &str,
    token: Option<&str>,
    timeout_ms: u64,
) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(timeout_ms),
    )
    .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(timeout_ms.max(400))))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_millis(timeout_ms.max(400))))
        .ok();
    let tok_hdr = token
        .map(|t| format!("X-DroidDOM-Token: {}\r\n", t))
        .unwrap_or_default();
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Connection: close\r\n\r\n",
        path, port, tok_hdr
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|e| e.to_string())?;
    parse_http_client_response(&resp)
}

fn tiny_http_post_auth(
    port: u16,
    path: &str,
    token: Option<&str>,
    json_body: &str,
    timeout_ms: u64,
) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(timeout_ms),
    )
    .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(timeout_ms.max(400))))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_millis(timeout_ms.max(400))))
        .ok();
    let tok_hdr = token
        .map(|t| format!("X-DroidDOM-Token: {}\r\n", t))
        .unwrap_or_default();
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        port,
        tok_hdr,
        json_body.len(),
        json_body
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|e| e.to_string())?;
    parse_http_client_response(&resp)
}

/// Minimal RFC 6455 Sec-WebSocket-Accept = Base64(SHA1(key + GUID)) without external crates.
fn compute_ws_accept(client_key: &str) -> String {
    let mut input = String::with_capacity(client_key.len() + 36);
    input.push_str(client_key.trim());
    input.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let digest = sha1_digest(input.as_bytes());
    base64_encode(&digest)
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;

        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn host_and_origin_validation_blocks_rebinding_and_foreign_origins() {
        assert!(validate_host_header(Some("127.0.0.1:27980"), 27980));
        assert!(validate_host_header(Some("LOCALHOST:27980"), 27980));
        assert!(!validate_host_header(Some("127.0.0.1:27981"), 27980));
        assert!(!validate_host_header(Some("evil.example:27980"), 27980));
        assert!(!validate_host_header(None, 27980));

        assert!(validate_origin_header(None, 27980));
        assert!(validate_origin_header(
            Some("http://127.0.0.1:27980"),
            27980
        ));
        assert!(validate_origin_header(
            Some("http://localhost:27980"),
            27980
        ));
        assert!(!validate_origin_header(Some("https://evil.com"), 27980));
        assert!(!validate_origin_header(Some("null"), 27980));
        assert!(!validate_origin_header(
            Some("http://127.0.0.1:9999"),
            27980
        ));

        assert!(is_json_content_type(Some("application/json")));
        assert!(is_json_content_type(Some(
            "application/json; charset=utf-8"
        )));
        assert!(!is_json_content_type(Some("text/plain")));
        assert!(!is_json_content_type(None));
    }

    #[test]
    fn token_generation_constant_time_compare_and_query_param() {
        let t1 = generate_random_hex_128();
        let t2 = generate_random_hex_128();
        assert_eq!(t1.len(), 32);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(t1, t2);
        assert!(ct_eq(&t1, &t1));
        assert!(!ct_eq(&t1, &t2));
        assert!(!ct_eq("abc", "abcd"));

        assert_eq!(
            extract_query_param("/ws?foo=1&token=deadbeef%21&bar=2", "token").as_deref(),
            Some("deadbeef!")
        );
        assert_eq!(extract_query_param("/ws", "token"), None);
    }

    #[test]
    fn http_header_parser_enforces_size_limit_and_parses_headers() {
        let req = b"POST /api/input HTTP/1.1\r\nHost: 127.0.0.1:27980\r\nOrigin: http://127.0.0.1:27980\r\nX-DroidDOM-Token: abc123\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: 14\r\n\r\n{\"op\":\"wake\"}";
        let mut cursor = BufReader::new(Cursor::new(req.as_slice()));
        let head = parse_http_head(&mut cursor).unwrap().unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/api/input");
        assert_eq!(head.auth_token.as_deref(), Some("abc123"));
        assert_eq!(head.content_len, 14);

        let huge_hdr = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:27980\r\nX-Spam: {}\r\n\r\n",
            "A".repeat(MAX_HTTP_HEADER_BYTES + 128)
        );
        let mut huge_cursor = BufReader::new(Cursor::new(huge_hdr.as_bytes()));
        let err = parse_http_head(&mut huge_cursor).unwrap_err();
        assert_eq!(err.0, 431);
    }

    #[test]
    fn ws_client_frame_unmasks_ping_payload_and_rejects_oversized() {
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let plain = b"hi!";
        let mut wire = vec![0x89u8, 0x80 | (plain.len() as u8)];
        wire.extend_from_slice(&mask);
        for (i, &b) in plain.iter().enumerate() {
            wire.push(b ^ mask[i & 3]);
        }
        let mut cur = Cursor::new(wire);
        let (op, payload) = read_client_ws_frame(&mut cur, MAX_WS_CLIENT_FRAME_BYTES).unwrap();
        assert_eq!(op, 0x9);
        assert_eq!(payload, b"hi!");

        let mut oversized = vec![0x82u8, 0x80 | 127];
        oversized.extend_from_slice(&((MAX_WS_CLIENT_FRAME_BYTES as u64) + 1).to_be_bytes());
        let mut cur2 = Cursor::new(oversized);
        assert!(read_client_ws_frame(&mut cur2, MAX_WS_CLIENT_FRAME_BYTES).is_err());

        // Generation-tagged binary video frame: [0x82, len=5, type=1, gen_hi=0, gen_lo=7, 0xAA, 0xBB]
        let frame = encode_ws_video_frame(1, 7, &[0xAA, 0xBB]);
        assert_eq!(frame, vec![0x82, 5, 1, 0, 7, 0xAA, 0xBB]);
    }

    #[test]
    fn client_queue_stream_config_barrier_evicts_older_gen_frames() {
        let mut q = ClientQueue::new();
        let old_f1 = Arc::new(encode_ws_video_frame(1, 1, &[1, 2, 3]));
        let old_f2 = Arc::new(encode_ws_video_frame(0, 1, &[4, 5, 6]));
        q.push_video(1, true, &old_f1);
        q.push_video(1, false, &old_f2);
        assert_eq!(q.video_count, 2);

        let cfg2 = encode_ws_frame(0x81, br#"{"type":"stream_config","gen":2}"#);
        q.push_stream_config(2, cfg2.clone());
        assert_eq!(q.video_count, 0);

        let new_f = Arc::new(encode_ws_video_frame(1, 2, &[9, 9]));
        q.push_video(2, true, &new_f);
        assert_eq!(q.video_count, 1);

        // Pop order MUST be strict: cfg2 first, then gen-2 keyframe (zero stale gen-1 frames!)
        assert_eq!(q.pop_next().unwrap(), cfg2);
        assert_eq!(q.pop_next().unwrap(), *new_f);
        assert!(q.pop_next().is_none());
    }

    #[test]
    fn client_queue_hidden_visibility_drops_video_and_preserves_control() {
        let mut q = ClientQueue::new();
        let ctrl = encode_ws_frame(0x81, br#"{"type":"control_state"}"#);
        let vid = Arc::new(encode_ws_video_frame(1, 1, &[1, 2]));
        q.push_control(ctrl.clone());
        q.push_video(1, true, &vid);
        assert!(q.set_visible(false));
        assert_eq!(q.video_count, 0);
        // Video pushed while hidden must be dropped
        q.push_video(1, true, &vid);
        assert_eq!(q.video_count, 0);
        assert_eq!(q.pop_next().unwrap(), ctrl);
        assert!(q.pop_next().is_none());
    }

    #[test]
    fn control_gate_reconciliation_expires_dead_user_pid_and_preserves_handoff() {
        let user_dead = ControlState {
            mode: "user".into(),
            reason: "Human touch".into(),
            since_epoch_ms: 1000,
            owner_pid: 999999,
        };
        let (res1, expired1) = reconcile_gate_state_with(user_dead, |_| false);
        assert!(expired1);
        assert_eq!(res1.mode, "agent");

        let user_alive = ControlState {
            mode: "user".into(),
            reason: "Human touch".into(),
            since_epoch_ms: 1000,
            owner_pid: 42,
        };
        let (res2, expired2) = reconcile_gate_state_with(user_alive, |p| p == 42);
        assert!(!expired2);
        assert_eq!(res2.mode, "user");

        let handoff = ControlState {
            mode: "handoff".into(),
            reason: "Solve CAPTCHA".into(),
            since_epoch_ms: 123456,
            owner_pid: 999999,
        };
        let (res3, expired3) = reconcile_gate_state_with(handoff, |_| false);
        assert!(!expired3);
        assert_eq!(res3.mode, "handoff");
        assert_eq!(res3.since_epoch_ms, 123456);
    }

    #[test]
    fn dismissed_record_expires_on_dead_owner_pid_or_ttl() {
        let now = 10_000_000_000u64;
        let alive_rec = UserDismissedRecord {
            owner_pid: 77,
            since_epoch_ms: now - 5_000,
        };
        assert!(is_dismissed_record_active(&alive_rec, now, |p| p == 77));
        assert!(!is_dismissed_record_active(&alive_rec, now, |_| false));

        let ttl_expired = UserDismissedRecord {
            owner_pid: 0,
            since_epoch_ms: now - DISMISSED_TTL_MS - 1,
        };
        assert!(!is_dismissed_record_active(&ttl_expired, now, |_| true));
    }

    #[test]
    fn bootstrap_script_injection_escapes_script_tags() {
        let html = "<!DOCTYPE html><html><head><title>T</title></head><body></body></html>";
        let injected = inject_deck_bootstrap(html, "tok123", "ser</script>", "Pixel\"9");
        assert!(injected.contains("window.__DROIDDOM_TOKEN=\"tok123\""));
        assert!(!injected.contains("ser</script>"));
        assert!(injected.contains("ser<\\/script>"));
    }

    #[test]
    fn user_prefs_roundtrip_and_sanitization() {
        let tmp_path = env::temp_dir().join(format!(
            "droiddom_test_prefs_{}_{}.json",
            std::process::id(),
            now_epoch_ms()
        ));
        let prefs = UserPrefs {
            pinned: true,
            mouse_shortcuts: false,
            quality_preset: "hd".into(),
            max_edge: 1440,
            bitrate: 8_000_000,
            fps: 60,
            wifi_port: 5566,
        };
        let patch = serde_json::to_value(&prefs).unwrap();
        update_and_persist_prefs_at(&tmp_path, &patch).unwrap();
        let loaded = load_user_prefs_from(&tmp_path);
        let _ = fs::remove_file(&tmp_path);
        assert_eq!(loaded, prefs);

        let dirty = UserPrefs {
            pinned: false,
            mouse_shortcuts: true,
            quality_preset: "bogus".into(),
            max_edge: 99999,
            bitrate: 100,
            fps: 240,
            wifi_port: 0,
        }
        .sanitized();
        assert_eq!(dirty.max_edge, MAX_STREAM_MAX_EDGE);
        assert_eq!(dirty.bitrate, MIN_STREAM_BITRATE);
        assert_eq!(dirty.fps, MAX_STREAM_FPS);
        assert_eq!(dirty.wifi_port, 5555);
        assert_eq!(dirty.quality_preset, "custom");
    }

    #[test]
    fn stream_quality_presets_and_clamping() {
        let def = UserPrefs::default();
        assert_eq!(
            normalize_stream_quality(Some("eco"), None, None, None, &def),
            ("eco".to_string(), 720, 1_500_000, 30)
        );
        assert_eq!(
            normalize_stream_quality(Some("balanced"), None, None, None, &def),
            ("balanced".to_string(), 1080, 4_000_000, 60)
        );
        assert_eq!(
            normalize_stream_quality(Some("hd"), None, None, None, &def),
            ("hd".to_string(), 1440, 8_000_000, 60)
        );
        assert_eq!(
            normalize_stream_quality(None, Some(100), Some(99_000_000), Some(5), &def),
            (
                "custom".to_string(),
                MIN_STREAM_MAX_EDGE,
                MAX_STREAM_BITRATE,
                MIN_STREAM_FPS
            )
        );
    }

    #[test]
    fn log_ring_buffer_caps_at_max_entries() {
        let mut ring = VecDeque::new();
        for i in 0..(MAX_HUB_LOGS + 35) {
            push_log_entry(&mut ring, json!({ "idx": i }));
        }
        assert_eq!(ring.len(), MAX_HUB_LOGS);
        assert_eq!(ring.front().unwrap()["idx"], json!(35));
        assert_eq!(ring.back().unwrap()["idx"], json!(MAX_HUB_LOGS + 34));
    }

    #[test]
    fn device_switch_state_and_hotplug_wifi_recovery_target() {
        let hub = LiveHub {
            serial: RwLock::new("USB12345".into()),
            active_hw_serial: RwLock::new("HW-999".into()),
            active_model: RwLock::new("Pixel_9".into()),
            active_rom: RwLock::new("AOSP".into()),
            active_android_version: RwLock::new("15".into()),
            conn_state: RwLock::new("connected".into()),
            session_epoch: AtomicU64::new(1),
            screen_power_off: AtomicBool::new(false),
            logs: Mutex::new(VecDeque::new()),
            prefs: Mutex::new(UserPrefs::default()),
            device_switch_lock: Mutex::new(()),
            cleanup_state: (Mutex::new(CleanupPhase::Running), Condvar::new()),
            privilege: PrivilegeMode::Auto,
            port: 27980,
            instance_id: "inst-test".into(),
            token: "tok-test".into(),
            owner_parent_pid: None,
            video_fwd_port: Mutex::new(50000),
            control: Mutex::new(ControlState::default_agent()),
            viewport: Mutex::new((1080, 2400, 0)),
            input_lock: Mutex::new(()),
            xray_state: Mutex::new(None),
            next_xray_scan_id: AtomicU64::new(0),
            stream: Mutex::new(StreamCoordinator::new()),
            next_client_id: AtomicU64::new(1),
            active_conns: AtomicUsize::new(0),
            shutdown_flag: AtomicBool::new(false),
            overlay_proxy: Arc::new(Mutex::new(None)),
        };

        assert!(hub.set_conn_state("waiting_for_device"));
        assert!(!hub.set_conn_state("waiting_for_device"));
        assert_eq!(hub.current_conn_state(), "waiting_for_device");

        let devices = vec![
            AdbDeviceInfo {
                serial: "USB12345".into(),
                state: "offline".into(),
                transport: "usb".into(),
                model: "Pixel_9".into(),
                product: "tokay".into(),
                android_version: "15".into(),
                hw_serial: "HW-999".into(),
            },
            AdbDeviceInfo {
                serial: "192.168.1.50:5555".into(),
                state: "device".into(),
                transport: "wifi".into(),
                model: "Pixel_9".into(),
                product: "tokay".into(),
                android_version: "15".into(),
                hw_serial: "HW-999".into(),
            },
        ];

        // When USB unplugs/goes offline, recovery seamlessly selects Wi-Fi counterpart by hw_serial
        let recovered = find_recovery_target(&devices, "USB12345", "HW-999").unwrap();
        assert_eq!(recovered.serial, "192.168.1.50:5555");
        assert_eq!(recovered.transport, "wifi");

        let prev = hub.apply_device_identity(
            &recovered.serial,
            &recovered.hw_serial,
            &recovered.model,
            "AOSP",
            &recovered.android_version,
        );
        assert_eq!(prev, "USB12345");
        assert_eq!(hub.active_serial(), "192.168.1.50:5555");
        assert_eq!(hub.active_hw_serial(), "HW-999");

        assert_eq!(
            extract_wifi_target_from_message(
                "Wi-Fi ADB ready & online at 192.168.1.50:5555 -> connected to 192.168.1.50:5555"
            )
            .as_deref(),
            Some("192.168.1.50:5555")
        );

        assert!(is_wireless_serial("192.168.1.50:5555"));
        assert!(is_wireless_serial("adb-XYZ._adb-tls-connect._tcp"));
        assert!(!is_wireless_serial("7582f0ad"));
    }

    #[test]
    fn prefs_merge_preserves_sibling_window_updates_and_unknown_fields() {
        let tmp_path = env::temp_dir().join(format!(
            "droiddom_test_prefs_merge_{}_{}.json",
            std::process::id(),
            now_epoch_ms()
        ));
        let initial = json!({
            "pinned": true,
            "mouseShortcuts": true,
            "customExtraFlag": "keep-me"
        });
        atomic_write_file(&tmp_path, initial.to_string().as_bytes()).unwrap();

        // Window 2 updates only mouseShortcuts; pinned=true & customExtraFlag MUST survive!
        let merged =
            update_and_persist_prefs_at(&tmp_path, &json!({ "mouseShortcuts": false })).unwrap();
        assert!(merged.pinned);
        assert!(!merged.mouse_shortcuts);

        let raw: Value = serde_json::from_str(&fs::read_to_string(&tmp_path).unwrap()).unwrap();
        let _ = fs::remove_file(&tmp_path);
        assert_eq!(raw["pinned"], json!(true));
        assert_eq!(raw["mouseShortcuts"], json!(false));
        assert_eq!(raw["customExtraFlag"], json!("keep-me"));
    }

    #[test]
    fn control_gate_migrates_across_usb_wifi_same_hw_and_resets_across_phones() {
        let ts = now_epoch_ms();
        let usb_ser = format!("TEST_USB_{}", ts);
        let wifi_ser = format!("10.0.0.9:{}", (ts % 40000) + 10000);
        let other_ser = format!("TEST_OTHER_{}", ts);

        let handoff = ControlState {
            mode: "handoff".into(),
            reason: "Solve CAPTCHA".into(),
            since_epoch_ms: ts,
            owner_pid: 0,
        };
        persist_control_gate_state(&usb_ser, &handoff);
        assert!(control_gate_file(&usb_ser).exists());

        // Same physical hw_serial (USB -> Wi-Fi): handoff migrates atomically to Wi-Fi serial
        let migrated = migrate_or_reset_control_gate(
            &usb_ser,
            "HW-SAME-1",
            &wifi_ser,
            "HW-SAME-1",
            &handoff,
            std::process::id(),
        );
        assert_eq!(migrated.mode, "handoff");
        assert!(!control_gate_file(&usb_ser).exists());
        assert!(control_gate_file(&wifi_ser).exists());

        // Different physical hw_serial: user mode on old device is cleared to agent
        let user_ctrl = ControlState {
            mode: "user".into(),
            reason: "Manual tap".into(),
            since_epoch_ms: ts,
            owner_pid: std::process::id(),
        };
        persist_control_gate_state(&wifi_ser, &user_ctrl);
        let switched = migrate_or_reset_control_gate(
            &wifi_ser,
            "HW-SAME-1",
            &other_ser,
            "HW-DIFF-2",
            &user_ctrl,
            std::process::id(),
        );
        assert_eq!(switched.mode, "agent");
        assert!(!control_gate_file(&wifi_ser).exists());
        let _ = fs::remove_file(control_gate_file(&usb_ser));
        let _ = fs::remove_file(control_gate_file(&wifi_ser));
        let _ = fs::remove_file(control_gate_file(&other_ser));
    }
}
