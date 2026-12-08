use crate::adb::{
    AdbDeviceInfo, DaemonClient, PrivilegeMode, atomic_write_file, check_agent_ok,
    daemon_auth_token, ensure_video_forward_port, invalidate_device_caches,
    invalidate_device_caches_for_port, list_adb_devices_detailed,
    resolve_hw_serial_cached_or_probe, resolve_serial, resolve_serial_detailed,
    sanitize_serial_for_filename, validate_serial,
};
use crate::cdp;
use crate::compiler::{PersistedSessionState, RawSnapshot, compile_semantic_dom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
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
const MAX_FILE_UPLOAD_BODY_BYTES: usize = 36 * 1024 * 1024;
const MAX_FILE_UPLOAD_RAW_BYTES: usize = 25 * 1024 * 1024;
const MAX_CLIPBOARD_TEXT_BYTES: usize = 256 * 1024;
const MAX_WS_CLIENT_FRAME_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;
const CLIENT_CONTROL_QUEUE_CAP: usize = 64;
const CLIENT_VIDEO_QUEUE_CAP: usize = 12;
const MAX_CACHED_GOP_FRAMES: usize = 60;
const LAUNCH_FAILURE_COOLDOWN_SECS: u64 = 30;
const DISMISSED_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_HUB_LOGS: usize = 200;
const RAPID_EOF_WINDOW: Duration = Duration::from_secs(10);
const STREAM_HEALTHY_RESET_SECS: Duration = Duration::from_secs(5);
const RAPID_EOF_BACKOFF_MS: [u64; 2] = [450, 1200];
const MIN_STREAM_MAX_EDGE: u32 = 480;
const MAX_STREAM_MAX_EDGE: u32 = 2160;
const MIN_STREAM_BITRATE: u32 = 500_000;
const MAX_STREAM_BITRATE: u32 = 12_000_000;
const MIN_STREAM_FPS: u32 = 10;
const MAX_STREAM_FPS: u32 = 60;
/// Per-viewer byte budget for queued video frames (in addition to `CLIENT_VIDEO_QUEUE_CAP` frames).
const CLIENT_VIDEO_QUEUE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Unified single-frame and cached-GOP byte cap (`X-P2-17`).
const MAX_VIDEO_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHED_GOP_BYTES: usize = 4 * 1024 * 1024;
/// Browser fallback reload grace window (`X-P0-02` / `X-BUG-P1-08`): preserves `user` gate &
/// screen-off across `F5` reloads; releases & wakes only if still 0 viewers after 4 seconds.
const BROWSER_RELOAD_GRACE: Duration = Duration::from_secs(4);
/// Secondary idle shutdown delay in standalone browser-fallback mode (`auto_open_window && had_viewer`).
const BROWSER_IDLE_SHUTDOWN_DELAY: Duration = Duration::from_secs(12);
/// Ongoing upstream video liveness deadline. `ScreenStreamer` emits `PKT_HEARTBEAT` every ~4s when
/// idle, so 15s of total silence means the encoder/pipeline is wedged and must be recovered.
const UPSTREAM_LIVENESS_TIMEOUT: Duration = Duration::from_secs(15);
/// Agent -> host video packet type 4: `[type=4, len=8, uptime_ms: u64 BE]` keep-alive.
const PKT_HEARTBEAT: u8 = 4;
/// Host-side wait for `/api/shutdown` (deck cleanup may spend up to 2.5s restoring display power).
const SHUTDOWN_RPC_TIMEOUT_MS: u64 = 4000;
/// One-time bootstrap nonce lifetime (`/?boot=<nonce>` -> `droiddom_sid` cookie exchange).
const BOOT_NONCE_TTL: Duration = Duration::from_secs(120);
const MAX_BOOT_NONCES: usize = 16;
const MAX_DECK_SESSIONS: usize = 32;
const SESSION_COOKIE_NAME: &str = "droiddom_sid";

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

/// Per-user configuration directory for Live Deck preferences (`P2-07`):
/// `%LOCALAPPDATA%\droiddom` (Windows), `~/Library/Application Support/droiddom` (macOS),
/// `$XDG_CONFIG_HOME/droiddom` or `~/.config/droiddom` (Linux/other Unix). Never shared `/tmp`.
fn user_config_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let dir = env::var_os("LOCALAPPDATA")
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(p).join("droiddom"));
    #[cfg(target_os = "macos")]
    let dir = env::var_os("HOME").filter(|p| !p.is_empty()).map(|h| {
        PathBuf::from(h)
            .join("Library")
            .join("Application Support")
            .join("droiddom")
    });
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let dir = env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty() && Path::new(p).is_absolute())
        .map(|p| PathBuf::from(p).join("droiddom"))
        .or_else(|| {
            env::var_os("HOME")
                .filter(|p| !p.is_empty())
                .map(|h| PathBuf::from(h).join(".config").join("droiddom"))
        });
    dir.unwrap_or_else(crate::adb::private_state_dir)
}

fn ensure_private_dir(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
}

fn prefs_file_path() -> PathBuf {
    user_config_dir().join("prefs.json")
}

/// Polls a kernel-held `adb::OsFileLock` until acquired or `timeout` elapses.
fn acquire_os_lock_blocking(
    path: &Path,
    metadata: &str,
    timeout: Duration,
) -> Result<crate::adb::OsFileLock, String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent);
    }
    let deadline = Instant::now() + timeout;
    loop {
        match crate::adb::OsFileLock::try_acquire(path, metadata) {
            Ok(lock) => return Ok(lock),
            Err(crate::adb::OsFileLockError::Contended(holder)) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "Timed out waiting for lock '{}' (held by {})",
                        path.display(),
                        holder
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(crate::adb::OsFileLockError::Io(e)) => return Err(e),
        }
    }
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
/// sibling Live Deck windows), merges `patch` keys, sanitizes, and writes atomically — the whole
/// read-merge-write runs under a kernel-held `OsFileLock` so concurrent decks never lose updates.
fn update_and_persist_prefs_at(path: &Path, patch: &Value) -> Result<UserPrefs, String> {
    let lock_path = path.with_extension("json.lock");
    let _prefs_lock = acquire_os_lock_blocking(
        &lock_path,
        &format!("prefs pid={}", std::process::id()),
        Duration::from_millis(2000),
    )?;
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
/// of the same physical device (`hw_serial`), keyed by verified `hw_serial` (`X-P0-04`) with
/// fail-closed disk verification (`X-BUG-P1-15`). Only releases `user` lock when switching to a
/// genuinely different physical phone (`P1-6`).
fn migrate_or_reset_control_gate(
    old_serial: &str,
    old_hw_serial: &str,
    new_serial: &str,
    new_hw_serial: &str,
    current_ctrl: &ControlState,
    owner_pid: u32,
) -> Result<ControlState, String> {
    if old_serial.is_empty() {
        let mut next_ctrl = load_and_reconcile_persisted_gate_for(new_serial, new_hw_serial);
        if next_ctrl.mode == "user" {
            next_ctrl.owner_pid = owner_pid;
            persist_control_gate_state(new_serial, new_hw_serial, &next_ctrl)?;
        }
        return Ok(next_ctrl);
    }
    if old_serial == new_serial {
        return Ok(current_ctrl.clone());
    }
    if is_same_physical_device(old_serial, old_hw_serial, new_serial, new_hw_serial) {
        let mut preserved = current_ctrl.clone();
        if preserved.mode == "user" && preserved.owner_pid == 0 {
            preserved.owner_pid = owner_pid;
        }
        let eff_hw = if !new_hw_serial.trim().is_empty() {
            new_hw_serial.trim()
        } else {
            old_hw_serial.trim()
        };
        if preserved.mode == "user" || preserved.mode == "handoff" {
            // Write & verify destination physical gate BEFORE removing old serial alias file (`X-P0-04`/`X-BUG-P1-15`)
            persist_control_gate_state(new_serial, eff_hw, &preserved)?;
            let old_alias = control_gate_file(old_serial);
            if old_alias != control_gate_primary_file(new_serial, eff_hw) {
                let _ = fs::remove_file(old_alias);
            }
        }
        return Ok(preserved);
    }

    if current_ctrl.mode == "user" {
        persist_control_gate_state(old_serial, old_hw_serial, &ControlState::default_agent())?;
    }
    let mut next_ctrl = load_and_reconcile_persisted_gate_for(new_serial, new_hw_serial);
    if next_ctrl.mode == "user" {
        next_ctrl.owner_pid = owner_pid;
        persist_control_gate_state(new_serial, new_hw_serial, &next_ctrl)?;
    }
    Ok(next_ctrl)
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
    #[serde(default)]
    hw_serial: String,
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
    StreamConfig(Vec<u8>),
    Video { is_key: bool, frame: Arc<Vec<u8>> },
}

struct ClientQueue {
    closed: bool,
    visible: bool,
    active_gen: u16,
    items: VecDeque<ClientQueueItem>,
    control_count: usize,
    video_count: usize,
    video_bytes: usize,
    awaiting_keyframe: bool,
}

impl ClientQueue {
    fn new() -> Self {
        Self {
            closed: false,
            visible: true,
            active_gen: 0,
            items: VecDeque::with_capacity(24),
            control_count: 0,
            video_count: 0,
            video_bytes: 0,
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

    /// Generation barrier: updates `active_gen` and evicts ALL older queued video/config frames
    /// BEFORE enqueuing the new `stream_config` (preserving all `Control` frames), safely handling
    /// follow-up codec reconfigs, generation wraparound, and pump restarts (`R2-P1-03`).
    fn push_stream_config(&mut self, stream_gen: u16, raw_frame: Vec<u8>) {
        if self.closed {
            return;
        }
        self.active_gen = stream_gen;
        self.items
            .retain(|it| matches!(it, ClientQueueItem::Control(_)));
        self.recount();
        self.awaiting_keyframe = false;
        self.items
            .push_back(ClientQueueItem::StreamConfig(raw_frame));
    }

    /// Enqueues one video frame. Bounded by BOTH frame count and bytes (`P1-15`): on overflow the
    /// GOP is marked discontinuous (all queued deltas dropped, further deltas discarded until an
    /// intact keyframe) and `true` is returned exactly once so the caller requests a fresh IDR.
    fn push_video(&mut self, stream_gen: u16, is_key: bool, raw_frame: &Arc<Vec<u8>>) -> bool {
        if self.closed || !self.visible {
            return false;
        }
        if self.active_gen > 0 && stream_gen != self.active_gen {
            return false;
        }
        if self.awaiting_keyframe && !is_key {
            return false;
        }
        let frame_len = raw_frame.len();
        // Enforce single-frame byte budget even for keyframes (`X-P2-17`)
        if frame_len > CLIENT_VIDEO_QUEUE_MAX_BYTES {
            self.items
                .retain(|it| !matches!(it, ClientQueueItem::Video { .. }));
            self.recount();
            self.awaiting_keyframe = true;
            return true;
        }
        if is_key {
            // A keyframe starts a fresh decodable group: older queued video is now redundant.
            if self.video_count > 0
                && (self.video_count >= CLIENT_VIDEO_QUEUE_CAP
                    || self.video_bytes + frame_len > CLIENT_VIDEO_QUEUE_MAX_BYTES)
            {
                self.items
                    .retain(|it| !matches!(it, ClientQueueItem::Video { .. }));
                self.recount();
            }
            self.awaiting_keyframe = false;
        } else if self.video_count >= CLIENT_VIDEO_QUEUE_CAP
            || self.video_bytes + frame_len > CLIENT_VIDEO_QUEUE_MAX_BYTES
        {
            self.items
                .retain(|it| !matches!(it, ClientQueueItem::Video { is_key: false, .. }));
            self.recount();
            self.awaiting_keyframe = true;
            return true;
        }
        self.items.push_back(ClientQueueItem::Video {
            is_key,
            frame: Arc::clone(raw_frame),
        });
        self.video_count += 1;
        self.video_bytes += frame_len;
        false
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
            ClientQueueItem::StreamConfig(frame) => Some(frame),
            ClientQueueItem::Video { frame, .. } => {
                self.video_count = self.video_count.saturating_sub(1);
                self.video_bytes = self.video_bytes.saturating_sub(frame.len());
                Some((*frame).clone())
            }
        }
    }

    fn recount(&mut self) {
        let mut c = 0usize;
        let mut v = 0usize;
        let mut vb = 0usize;
        for it in &self.items {
            match it {
                ClientQueueItem::Control(_) => c += 1,
                ClientQueueItem::Video { frame, .. } => {
                    v += 1;
                    vb += frame.len();
                }
                ClientQueueItem::StreamConfig(_) => {}
            }
        }
        self.control_count = c;
        self.video_count = v;
        self.video_bytes = vb;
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

    fn push_video(&self, stream_gen: u16, is_key: bool, raw_frame: &Arc<Vec<u8>>) -> bool {
        if let Ok(mut q) = self.queue.lock() {
            let needs_idr = q.push_video(stream_gen, is_key, raw_frame);
            self.cv.notify_one();
            needs_idr
        } else {
            false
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
    /// Published ONLY after `auth <token>\n` was written AND the Line-1 greeting was read (`P1-14`).
    upstream_writer: Option<TcpStream>,
    /// Shutdown-only handle to the in-flight upstream socket (published right after connect so a
    /// stop can interrupt the auth/greeting phase; NEVER used to write control bytes).
    upstream_conn: Option<TcpStream>,
    /// Monotonic `streamGen` advertised in Line-1 video greeting JSON (`X-BUG-P1-09`).
    upstream_stream_gen: Option<u64>,
    /// IDR requested while the upstream writer was not yet authenticated; flushed on publish.
    pending_idr: bool,
    /// Viewer hide requested before Line-1 greeting finished; flushed as `'P'` once authenticated (`X-BUG-P1-09`).
    pending_hide: bool,
    latest_stream_init: Option<(u16, String)>,
    latest_gop: VecDeque<(bool, Arc<Vec<u8>>)>,
    latest_gop_bytes: usize,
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
            upstream_conn: None,
            upstream_stream_gen: None,
            pending_idr: false,
            pending_hide: false,
            latest_stream_init: None,
            latest_gop: VecDeque::with_capacity(MAX_CACHED_GOP_FRAMES),
            latest_gop_bytes: 0,
            gop_complete: false,
        }
    }

    fn visible_client_count(&self) -> usize {
        self.clients.iter().filter(|c| c.is_visible()).count()
    }

    fn reset_gop_cache(&mut self) {
        self.latest_stream_init = None;
        self.latest_gop.clear();
        self.latest_gop_bytes = 0;
        self.gop_complete = false;
    }

    /// Replays the cached `(stream_config, contiguous GOP)` into a late-joining viewer. Returns
    /// `true` only if the FULL GOP was enqueued intact; any queue overflow (discontinuity) or a
    /// missing GOP returns `false` so the caller requests a fresh IDR (`P1-15`).
    fn hydrate_client(&self, client: &WsClientHandle) -> bool {
        if let Some((stream_gen, init_json)) = &self.latest_stream_init {
            client.push_stream_config(*stream_gen, encode_ws_frame(0x81, init_json.as_bytes()));
            if self.gop_complete && !self.latest_gop.is_empty() {
                let mut intact = true;
                for (is_key, frame) in &self.latest_gop {
                    if client.push_video(*stream_gen, *is_key, frame) {
                        intact = false;
                    }
                }
                return intact;
            }
            return false;
        }
        false
    }

    /// Writes `'R'` (request IDR) to the authenticated upstream socket, or queues it until the
    /// writer is published after auth + greeting (never ahead of the auth line).
    fn send_idr_request(&mut self) {
        if let Some(ref sock) = self.upstream_writer
            && let Ok(mut w) = sock.try_clone()
        {
            self.pending_idr = false;
            let _ = w.write_all(b"R").and_then(|_| w.flush());
        } else {
            self.pending_idr = true;
        }
    }

    fn stop_upstream_socket(&mut self) {
        self.pending_idr = false;
        self.pending_hide = false;
        self.upstream_stream_gen = None;
        if let Some(sock) = self.upstream_writer.take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
        if let Some(sock) = self.upstream_conn.take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }

    /// Transient viewer-hide pause (`P1-26` / `X-BUG-P1-09`): writes `'P'` + `Shutdown::Write`
    /// half-close (avoiding TCP RST) and returns `(sock, streamGen)` so the caller can drain peer
    /// FIN (500ms cap) and send `stream_pause\t<gen>` via command channel when `screen_power_off`.
    /// If the handshake hasn't finished yet, records `pending_hide` so the pump pauses cleanly
    /// right after Line-1 greeting instead of abruptly aborting and waking the OLED panel.
    fn pause_upstream_for_hide(
        &mut self,
        preserve_screen_off: bool,
    ) -> Option<(TcpStream, Option<u64>)> {
        self.pending_idr = false;
        let stream_gen = self.upstream_stream_gen.take();
        if let Some(sock) = self.upstream_writer.take() {
            self.pending_hide = false;
            // Drop `upstream_conn` without `Shutdown::Both` so we never RST the half-closed socket
            let _ = self.upstream_conn.take();
            if let Ok(mut w) = sock.try_clone() {
                let _ = w.write_all(b"P").and_then(|_| w.flush());
            }
            let _ = sock.shutdown(Shutdown::Write);
            return Some((sock, stream_gen));
        }
        if self.upstream_conn.is_some() {
            if preserve_screen_off {
                self.pending_hide = true;
            } else if let Some(sock) = self.upstream_conn.take() {
                let _ = sock.shutdown(Shutdown::Both);
            }
        }
        None
    }
}

fn drain_socket_fin(mut sock: TcpStream, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match sock.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(e) if is_read_timeout(&e) => continue,
            Err(_) => break,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RapidEofDecision {
    RetryAfter(Duration),
    CircuitBreak,
}

#[derive(Debug, Default)]
struct RapidEofTracker {
    rapid_eof_count: u32,
    window_started_at: Option<Instant>,
    stream_first_frame_at: Option<Instant>,
    last_stream_healthy_at: Option<Instant>,
    conflict_paused: bool,
}

impl RapidEofTracker {
    fn new() -> Self {
        Self::default()
    }

    fn reset_for_manual_retry(&mut self) {
        self.rapid_eof_count = 0;
        self.window_started_at = None;
        self.stream_first_frame_at = None;
        self.conflict_paused = false;
    }

    fn on_pump_started(&mut self) {
        self.stream_first_frame_at = None;
    }

    /// Resets `rapid_eof_count` once frames have flowed continuously for `>= 5s`.
    /// NOTE: never clears `conflict_paused` — only an explicit user Reconnect or a session change
    /// may re-arm a tripped circuit breaker (`P1-17`).
    fn on_frame_received(&mut self, now: Instant) {
        let first = *self.stream_first_frame_at.get_or_insert(now);
        if now.saturating_duration_since(first) >= STREAM_HEALTHY_RESET_SECS {
            self.rapid_eof_count = 0;
            self.window_started_at = None;
            self.last_stream_healthy_at = Some(now);
        }
    }

    /// Records a video drop while the device remains `"device"` (online) in ADB.
    /// Applies `450ms` -> `1200ms` backoff and trips the circuit breaker at `>= 3` drops within 10s.
    fn record_online_drop(&mut self, now: Instant) -> RapidEofDecision {
        if let Some(first) = self.stream_first_frame_at
            && now.saturating_duration_since(first) >= STREAM_HEALTHY_RESET_SECS
        {
            self.rapid_eof_count = 0;
            self.window_started_at = None;
            self.last_stream_healthy_at = Some(now);
        } else if let Some(win_start) = self.window_started_at
            && now.saturating_duration_since(win_start) > RAPID_EOF_WINDOW
        {
            self.rapid_eof_count = 0;
            self.window_started_at = None;
        }
        self.stream_first_frame_at = None;

        if let Some(healthy_at) = self.last_stream_healthy_at
            && let Some(win_start) = self.window_started_at
            && healthy_at >= win_start
        {
            self.rapid_eof_count = 0;
            self.window_started_at = None;
        }

        if self.window_started_at.is_none() {
            self.window_started_at = Some(now);
        }
        self.rapid_eof_count = self.rapid_eof_count.saturating_add(1);

        let idx = (self.rapid_eof_count as usize).saturating_sub(1);
        if let Some(&delay_ms) = RAPID_EOF_BACKOFF_MS.get(idx) {
            RapidEofDecision::RetryAfter(Duration::from_millis(delay_ms))
        } else {
            self.conflict_paused = true;
            RapidEofDecision::CircuitBreak
        }
    }

    fn mark_conflict_paused(&mut self) -> bool {
        if self.conflict_paused {
            false
        } else {
            self.conflict_paused = true;
            true
        }
    }

    fn is_conflict_paused(&self) -> bool {
        self.conflict_paused
    }
}

/// Kernel-held deck lease file keyed by one identity component (`hw:<hw_serial>` or
/// `serial:<serial>`), stored in the private per-user state dir (`P1-10`/`P1-11`).
fn deck_lock_file(key: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(key);
    crate::adb::private_state_dir().join(format!("deck_{}.lock", safe))
}

/// Lock keys covering a phone's physical identity: the hardware serial (shared by its USB and
/// Wi-Fi transports) plus the transport serial (covers phones whose `hw_serial` is unknown).
fn deck_lock_keys(serial: &str, hw_serial: &str) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    let hw = hw_serial.trim();
    if !hw.is_empty() {
        keys.push(format!("hw_{}", hw));
    }
    let s = serial.trim();
    if !s.is_empty() {
        keys.push(format!("serial_{}", s));
    }
    keys
}

#[derive(Debug, PartialEq, Eq)]
enum DeckLockAcquireError {
    /// Another live process holds the kernel lock (`holder` = its lock metadata).
    Contended {
        holder: String,
    },
    Io(String),
}

/// Exclusive per-PHYSICAL-phone Live Deck lease backed by kernel file locks (`LockFileEx` /
/// `flock`) held via open handles for the whole deck lifetime. There is no unlink-reclaim path:
/// a crashed owner's lock is released by the kernel, eliminating the stale-lock TOCTOU (`P1-10`)
/// and concurrent USB + Wi-Fi launches for the same phone (`P1-11`).
struct DeckLockGuard {
    locks: Vec<crate::adb::OsFileLock>,
    keys: Vec<String>,
}

/// Pending lock extension acquired before a device switch/reconnect and committed ONLY on
/// success (`X-BUG-P1-12`): dropping without committing releases newly acquired locks cleanly.
struct PendingDeckLock {
    locks: Vec<crate::adb::OsFileLock>,
    keys: Vec<String>,
}

impl DeckLockGuard {
    fn acquire_for_device(
        serial: &str,
        hw_serial: &str,
        instance_id: &str,
    ) -> Result<Self, DeckLockAcquireError> {
        let keys = deck_lock_keys(serial, hw_serial);
        let paths: Vec<PathBuf> = keys.iter().map(|k| deck_lock_file(k)).collect();
        Self::acquire_paths(&paths, keys, instance_id)
    }

    fn acquire_paths(
        paths: &[PathBuf],
        keys: Vec<String>,
        instance_id: &str,
    ) -> Result<Self, DeckLockAcquireError> {
        let meta = format!("{}:{}", std::process::id(), instance_id);
        let mut locks = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(parent) = path.parent() {
                ensure_private_dir(parent);
            }
            match crate::adb::OsFileLock::try_acquire(path, &meta) {
                Ok(lock) => locks.push(lock),
                Err(crate::adb::OsFileLockError::Contended(holder)) => {
                    // Previously acquired locks drop here (released by the kernel handle close)
                    return Err(DeckLockAcquireError::Contended { holder });
                }
                Err(crate::adb::OsFileLockError::Io(e)) => {
                    return Err(DeckLockAcquireError::Io(format!(
                        "Failed acquiring deck lock '{}': {}",
                        path.display(),
                        e
                    )));
                }
            }
        }
        Ok(Self { locks, keys })
    }

    fn covers_key(&self, key: &str) -> bool {
        self.keys.iter().any(|k| k == key)
    }

    /// Acquires missing lock keys for `(serial, hw_serial)` into a rollback-safe `PendingDeckLock`
    /// that is merged into `self` ONLY when the caller commits (`X-BUG-P1-12`).
    fn prepare_extend_for_device(
        &self,
        serial: &str,
        hw_serial: &str,
        instance_id: &str,
    ) -> Result<PendingDeckLock, DeckLockAcquireError> {
        let missing: Vec<String> = deck_lock_keys(serial, hw_serial)
            .into_iter()
            .filter(|k| !self.covers_key(k))
            .collect();
        if missing.is_empty() {
            return Ok(PendingDeckLock {
                locks: Vec::new(),
                keys: Vec::new(),
            });
        }
        let paths: Vec<PathBuf> = missing.iter().map(|k| deck_lock_file(k)).collect();
        let mut extra = Self::acquire_paths(&paths, missing, instance_id)?;
        Ok(PendingDeckLock {
            locks: std::mem::take(&mut extra.locks),
            keys: std::mem::take(&mut extra.keys),
        })
    }

    fn commit_extension(&mut self, mut pending: PendingDeckLock) {
        self.locks.append(&mut pending.locks);
        self.keys.append(&mut pending.keys);
    }

    #[cfg(test)]
    fn extend_for_device(
        &mut self,
        serial: &str,
        hw_serial: &str,
        instance_id: &str,
    ) -> Result<(), DeckLockAcquireError> {
        let pending = self.prepare_extend_for_device(serial, hw_serial, instance_id)?;
        self.commit_extension(pending);
        Ok(())
    }

    fn release(&mut self) {
        self.locks.clear();
        self.keys.clear();
    }
}

impl std::fmt::Debug for DeckLockGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeckLockGuard")
            .field("keys", &self.keys)
            .field("lock_count", &self.locks.len())
            .finish()
    }
}

impl Drop for DeckLockGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn deck_lock_contended_owner_pid(holder: &str) -> Option<u32> {
    holder
        .trim()
        .split(':')
        .next()
        .and_then(|p| p.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
}
/// Atomic snapshot of the active device session (`P0-01`): serial, hardware serial and epoch are
/// published together under ONE `RwLock`, so a request can never validate Phone A's epoch and then
/// dispatch to Phone B's serial. Device-scoped HTTP routes hold a READ lease across validation +
/// device dispatch; switches / hot-plug reconnects / shutdown take the WRITE lock to commit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveSessionIdentity {
    serial: String,
    hw_serial: String,
    epoch: u64,
    /// `true` while a switch / hot-plug reconnect / shutdown is mid-flight: device-scoped requests
    /// are refused (409) until the next identity is committed.
    transitioning: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionLeaseError {
    Missing,
    Malformed,
    Stale {
        current_epoch: u64,
        active_serial: String,
    },
    Transitioning {
        current_epoch: u64,
        active_serial: String,
    },
}

impl SessionLeaseError {
    fn status_and_body(&self) -> (u16, Value) {
        match self {
            SessionLeaseError::Missing => (
                400,
                json!({
                    "ok": false,
                    "code": "MISSING_SESSION_EPOCH",
                    "error": "Device-scoped request requires integer `sessionEpoch`"
                }),
            ),
            SessionLeaseError::Malformed => (
                400,
                json!({
                    "ok": false,
                    "code": "MISSING_SESSION_EPOCH",
                    "error": "`sessionEpoch` must be a non-negative integer"
                }),
            ),
            SessionLeaseError::Stale {
                current_epoch,
                active_serial,
            } => (
                409,
                json!({
                    "ok": false,
                    "code": "STALE_SESSION",
                    "error": "Active device session changed; stale request dropped",
                    "sessionEpoch": current_epoch,
                    "activeSerial": active_serial
                }),
            ),
            SessionLeaseError::Transitioning {
                current_epoch,
                active_serial,
            } => (
                409,
                json!({
                    "ok": false,
                    "code": "STALE_SESSION",
                    "error": "Device session is switching; request dropped",
                    "transitioning": true,
                    "sessionEpoch": current_epoch,
                    "activeSerial": active_serial
                }),
            ),
        }
    }
}

/// Pure `sessionEpoch` (+ optional `expectedSerial`) validation against one identity snapshot.
/// Missing / non-integer epochs are rejected (400) — never silently accepted (`P0-01`).
fn validate_session_request(
    ident: &ActiveSessionIdentity,
    req_epoch: Option<&Value>,
    expected_serial: Option<&str>,
) -> Result<(), SessionLeaseError> {
    let epoch = match req_epoch {
        None | Some(Value::Null) => return Err(SessionLeaseError::Missing),
        Some(v) => v.as_u64().ok_or(SessionLeaseError::Malformed)?,
    };
    if ident.transitioning {
        return Err(SessionLeaseError::Transitioning {
            current_epoch: ident.epoch,
            active_serial: ident.serial.clone(),
        });
    }
    let serial_mismatch = expected_serial
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| s != ident.serial);
    if epoch != ident.epoch || serial_mismatch {
        return Err(SessionLeaseError::Stale {
            current_epoch: ident.epoch,
            active_serial: ident.serial.clone(),
        });
    }
    Ok(())
}

/// Pure `POST /api/control` validation (`X-P0-03`):
/// - UI callers (`require_epoch == true` or `req_epoch.is_some()`) MUST provide a valid matching
///   `sessionEpoch` (and matching `expectedSerial` if present).
/// - CLI/MCP callers without `sessionEpoch` MUST provide a matching `expectedSerial` (or same
///   verified `hw_serial`) so a hub that switched to Phone B returns `409 STALE_SESSION` instead
///   of mutating Phone B's gate!
fn validate_control_request(
    ident: &ActiveSessionIdentity,
    req_epoch: Option<&Value>,
    expected_serial: Option<&str>,
    expected_hw_serial: Option<&str>,
    require_epoch: bool,
) -> Result<(), SessionLeaseError> {
    let has_epoch = req_epoch.is_some_and(|v| !v.is_null());
    if require_epoch || has_epoch {
        return validate_session_request(ident, req_epoch, expected_serial);
    }
    let exp = expected_serial
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(SessionLeaseError::Missing)?;
    if ident.transitioning {
        return Err(SessionLeaseError::Transitioning {
            current_epoch: ident.epoch,
            active_serial: ident.serial.clone(),
        });
    }
    let matches_serial = exp == ident.serial;
    let matches_hw = !ident.hw_serial.is_empty()
        && expected_hw_serial
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|hw| hw == ident.hw_serial);
    if !matches_serial && !matches_hw {
        return Err(SessionLeaseError::Stale {
            current_epoch: ident.epoch,
            active_serial: ident.serial.clone(),
        });
    }
    Ok(())
}

/// Parses `sessionEpoch` from a query string into a JSON value for `validate_session_request`
/// (numeric -> Number, anything else -> String so it is reported as malformed).
fn query_session_epoch_value(raw_path: &str) -> Option<Value> {
    let raw = extract_query_param(raw_path, "sessionEpoch")?;
    match raw.trim().parse::<u64>() {
        Ok(n) => Some(json!(n)),
        Err(_) => Some(Value::String(raw)),
    }
}

/// Short-lived session state replacing blocking-I/O `RwLock` leases (`X-BUG-P1-07`):
/// `/api/health`, `/api/control-gate`, and `/api/control` read/commit under this nanosecond mutex
/// and NEVER block behind a 60s file upload or pending device switch!
struct SessionState {
    ident: ActiveSessionIdentity,
    in_flight: usize,
}

struct SessionLease<'a> {
    hub: &'a LiveHub,
    serial: String,
    #[allow(dead_code)]
    hw_serial: String,
    epoch: u64,
}

impl Drop for SessionLease<'_> {
    fn drop(&mut self) {
        let (lock, cvar) = &self.hub.session;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight = st.in_flight.saturating_sub(1);
        if st.in_flight == 0 {
            cvar.notify_all();
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ViewerRendererState {
    webcodecs_supported: Option<bool>,
    first_frame_painted: bool,
    session_epoch: u64,
    stream_gen: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct StreamConflictInfo {
    kind: String, // "competing_owner" | "rapid_eof"
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_serial: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadGraceAction {
    Cancelled,
    CleanupOnly,
    CleanupAndScheduleIdleShutdown,
}

fn evaluate_reload_grace_expiry(
    gen_matches: bool,
    shutdown: bool,
    client_count: usize,
    auto_open_window: bool,
    had_viewer: bool,
    has_native_overlay: bool,
) -> ReloadGraceAction {
    if !gen_matches || shutdown || client_count > 0 || has_native_overlay {
        return ReloadGraceAction::Cancelled;
    }
    if auto_open_window && had_viewer {
        ReloadGraceAction::CleanupAndScheduleIdleShutdown
    } else {
        ReloadGraceAction::CleanupOnly
    }
}

fn host_os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

fn session_cookie_name(port: u16) -> String {
    format!("{}_{}", SESSION_COOKIE_NAME, port)
}

struct LiveHub {
    session: (Mutex<SessionState>, Condvar),
    active_model: RwLock<String>,
    active_rom: RwLock<String>,
    active_android_version: RwLock<String>,
    conn_state: RwLock<String>, // "connected" | "reconnecting" | "waiting_for_device"
    screen_power_off: AtomicBool,
    device_interactive: AtomicBool,
    rotation_frozen: AtomicBool,
    conflict_reason: Mutex<Option<StreamConflictInfo>>,
    active_touch_pointer: Mutex<Option<(String, f64, f64)>>,
    logs: Mutex<VecDeque<Value>>,
    prefs: Mutex<UserPrefs>,
    /// Transition lock serializing switch / hot-plug / waiting-state side effects / shutdown.
    device_switch_lock: Mutex<()>,
    cleanup_state: (Mutex<CleanupPhase>, Condvar),
    display_restored_on_shutdown: AtomicBool,
    deck_lock: Mutex<Option<DeckLockGuard>>,
    stream_health: Mutex<RapidEofTracker>,
    caches_invalidated_serial: Mutex<Option<String>>,
    privilege: PrivilegeMode,
    port: u16,
    auto_open_window: bool,
    had_viewer: AtomicBool,
    viewer_grace_gen: AtomicU64,
    instance_id: String,
    token: String,
    /// One-time bootstrap nonces (nonce -> expiry) handed only to the launched overlay/browser.
    boot_nonces: Mutex<HashMap<String, Instant>>,
    /// Valid `droiddom_sid_<port>` HttpOnly session cookies in LRU order (`X-P2-18`).
    deck_sessions: Mutex<VecDeque<String>>,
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
    /// Per-viewer renderer readiness keyed by WS client id (`X-BUG-P1-18`).
    viewer_renderers: Mutex<HashMap<u64, ViewerRendererState>>,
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
    fn session_snapshot(&self) -> ActiveSessionIdentity {
        self.session
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ident
            .clone()
    }

    fn active_serial(&self) -> String {
        self.session_snapshot().serial
    }

    fn active_hw_serial(&self) -> String {
        self.session_snapshot().hw_serial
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
        self.session_snapshot().epoch
    }

    fn current_conflict_json(&self) -> Value {
        self.conflict_reason
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|c| serde_json::to_value(c).ok())
            .unwrap_or(Value::Null)
    }

    fn reset_viewer_first_frame_flags(&self) {
        let mut map = self.viewer_renderers.lock().unwrap();
        for st in map.values_mut() {
            st.first_frame_painted = false;
            st.stream_gen = 0;
        }
    }

    /// Acquires a non-blocking RAII `SessionLease` under the nanosecond `Mutex<SessionState>`
    /// (`X-BUG-P1-07`). Never holds any OS lock across blocking I/O!
    fn acquire_session_lease(
        &self,
        req_epoch: Option<&Value>,
        expected_serial: Option<&str>,
    ) -> Result<SessionLease<'_>, SessionLeaseError> {
        let mut st = self.session.0.lock().unwrap_or_else(|e| e.into_inner());
        validate_session_request(&st.ident, req_epoch, expected_serial)?;
        st.in_flight += 1;
        Ok(SessionLease {
            hub: self,
            serial: st.ident.serial.clone(),
            hw_serial: st.ident.hw_serial.clone(),
            epoch: st.ident.epoch,
        })
    }

    /// Starts a device transition: atomically marks `transitioning = true` and bumps `epoch` under
    /// the short mutex, then waits on the `Condvar` (releasing the mutex while waiting so
    /// `/api/health`, `/api/control-gate`, and `/api/control` stay non-blocking!) until all
    /// in-flight device leases drop (`X-BUG-P1-07`).
    fn begin_session_transition(&self) -> u64 {
        let (lock, cvar) = &self.session;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.ident.epoch = st.ident.epoch.wrapping_add(1).max(1);
        st.ident.transitioning = true;
        let epoch = st.ident.epoch;
        while st.in_flight > 0 {
            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        epoch
    }

    /// Reverts a failed transition (same device stays active) under a fresh epoch.
    fn abort_session_transition(&self) -> u64 {
        let mut st = self.session.0.lock().unwrap_or_else(|e| e.into_inner());
        st.ident.epoch = st.ident.epoch.wrapping_add(1).max(1);
        st.ident.transitioning = false;
        st.ident.epoch
    }

    /// Atomically publishes `(serial, hw_serial, epoch)` for the newly active device.
    /// Returns `(old_serial, new_epoch)`.
    fn commit_device_identity(
        &self,
        new_serial: &str,
        hw_serial: &str,
        model: &str,
        rom: &str,
        android_version: &str,
    ) -> (String, u64) {
        let (old_serial, new_epoch) = {
            let mut st = self.session.0.lock().unwrap_or_else(|e| e.into_inner());
            let old = std::mem::replace(&mut st.ident.serial, new_serial.to_string());
            if !hw_serial.is_empty() || old != new_serial {
                st.ident.hw_serial = hw_serial.to_string();
            }
            st.ident.epoch = st.ident.epoch.wrapping_add(1).max(1);
            st.ident.transitioning = false;
            (old, st.ident.epoch)
        };
        self.reset_viewer_first_frame_flags();
        if !model.is_empty() {
            *self.active_model.write().unwrap() = model.to_string();
        }
        if !rom.is_empty() {
            *self.active_rom.write().unwrap() = rom.to_string();
        }
        if !android_version.is_empty() || old_serial != new_serial {
            *self.active_android_version.write().unwrap() = android_version.to_string();
        }
        (old_serial, new_epoch)
    }

    fn set_conn_state(&self, next: &str) -> bool {
        let mut guard = self.conn_state.write().unwrap();
        if *guard == next {
            return false;
        }
        *guard = next.to_string();
        true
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

    /// Mints a one-time bootstrap URL (`/?boot=<nonce>`) for the overlay / browser launcher.
    fn mint_boot_url(&self) -> String {
        let nonce = generate_random_hex_128();
        if let Ok(mut map) = self.boot_nonces.lock() {
            let now = Instant::now();
            map.retain(|_, exp| *exp > now);
            while map.len() >= MAX_BOOT_NONCES {
                let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, exp)| **exp)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                map.remove(&oldest);
            }
            map.insert(nonce.clone(), now + BOOT_NONCE_TTL);
        }
        format!("http://127.0.0.1:{}/?boot={}", self.port, nonce)
    }

    /// Redeems a bootstrap nonce exactly once; returns a session id (reusing `existing_sid` if
    /// already valid on this browser profile, else minting a fresh one with LRU eviction `X-P2-18`).
    fn redeem_boot_nonce(&self, nonce: &str, existing_sid: Option<&str>) -> Option<String> {
        let mut nonces = self.boot_nonces.lock().ok()?;
        let mut sessions = self.deck_sessions.lock().ok()?;
        redeem_boot_nonce_in(
            &mut nonces,
            &mut sessions,
            nonce,
            existing_sid,
            Instant::now(),
        )
    }

    fn is_valid_deck_session(&self, sid: &str) -> bool {
        let Ok(mut sessions) = self.deck_sessions.lock() else {
            return false;
        };
        if let Some(pos) = sessions.iter().position(|known| ct_eq(known, sid)) {
            if let Some(val) = sessions.remove(pos) {
                sessions.push_back(val);
            }
            true
        } else {
            false
        }
    }

    fn update_discovery_for_serial_switch(
        &self,
        old_serial: &str,
        new_serial: &str,
        hw_serial: &str,
    ) {
        if !old_serial.is_empty() && old_serial != new_serial {
            remove_discovery_if_owned(old_serial, &self.instance_id);
        }
        if new_serial.is_empty() {
            return;
        }
        let rec = LiveDiscoveryRecord {
            port: self.port,
            serial: new_serial.to_string(),
            hw_serial: hw_serial.to_string(),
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

    fn has_visible_clients(&self) -> bool {
        let st = self.stream.lock().unwrap();
        !st.paused_for_visibility && st.visible_client_count() > 0
    }

    /// Returns `Some(owner)` if the discovery file on disk for `serial` now belongs to a
    /// DIFFERENT live Live Deck instance whose PID is still alive.
    fn competing_discovery_owner(&self, serial: &str) -> Option<LiveDiscoveryRecord> {
        let rec = read_discovery_record(serial)?;
        if ct_eq(&rec.instance_id, &self.instance_id) {
            return None;
        }
        if rec.pid > 0 && !is_pid_alive(rec.pid) {
            return None;
        }
        Some(rec)
    }

    /// Pauses the video pump cleanly when another live Live Deck instance owns `serial`,
    /// preventing ping-pong eviction & reconnect storms, and persists structured conflict info (`X-UX-P1-02`).
    fn pause_for_competing_owner(&self, serial: &str, owner: &LiveDiscoveryRecord) {
        self.stop_video_pump_cleanly();
        let message = format!(
            "Another DroidDOM Live Deck (:{}) is currently connected to {}. Close the other window or click Reconnect to retry.",
            owner.port, serial
        );
        *self.conflict_reason.lock().unwrap() = Some(StreamConflictInfo {
            kind: "competing_owner".into(),
            message: message.clone(),
            owner_port: Some(owner.port),
            owner_serial: Some(owner.serial.clone()),
        });
        let newly_paused = self.stream_health.lock().unwrap().mark_conflict_paused();
        if newly_paused {
            self.push_log(
                "warn",
                format!(
                    "Another Live Deck instance (pid {}, port {}) now owns {} — pausing video pump to avoid reconnect storm.",
                    owner.pid, owner.port, serial
                ),
            );
            let payload = json!({
                "type": "stream_error",
                "error": "STREAM_CONFLICT",
                "kind": "competing_owner",
                "ownerPort": owner.port,
                "ownerSerial": owner.serial,
                "message": message
            })
            .to_string();
            self.broadcast_text(&payload);
        }
    }

    fn finish_hide_pause(self: &Arc<Self>, handle: Option<(TcpStream, Option<u64>)>) {
        let Some((sock, stream_gen)) = handle else {
            return;
        };
        let screen_off = self.screen_power_off.load(Ordering::SeqCst);
        let snap = self.session_snapshot();
        let privilege = self.privilege;
        let _ = thread::Builder::new()
            .name("droiddom-hide-pause".into())
            .spawn(move || {
                if screen_off
                    && let Some(sg) = stream_gen
                    && !snap.serial.is_empty()
                    && let Ok(mut c) = DaemonClient::connect_or_spawn(Some(&snap.serial), privilege)
                {
                    let _ = c.request_with_timeout(&format!("stream_pause\t{}", sg), 500);
                }
                drain_socket_fin(sock, Duration::from_millis(500));
            });
    }

    /// Queries live `screenPowerOff`, `interactive`, and `rotationFrozen` from the agent on unhide
    /// or reconnect (`X-UX-P1-09` / `X-UX-P1-10`), fenced on `(serial, sessionEpoch)` (`X-BUG-P1-11`).
    fn sync_live_device_power_state_async(self: &Arc<Self>) {
        let snap = self.session_snapshot();
        if snap.serial.is_empty() || snap.transitioning || self.current_conn_state() != "connected"
        {
            return;
        }
        let hub = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("droiddom-power-sync".into())
            .spawn(move || {
                let Ok(mut c) = DaemonClient::connect_or_spawn(Some(&snap.serial), hub.privilege)
                else {
                    return;
                };
                let Ok(raw) = c.request_with_timeout("info", 1500) else {
                    return;
                };
                let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                    return;
                };
                if !session_still_current(&hub, &snap.serial, snap.epoch) {
                    return;
                }
                let off = v
                    .get("screenPowerOff")
                    .and_then(|b| b.as_bool())
                    .unwrap_or_else(|| hub.screen_power_off.load(Ordering::SeqCst));
                let interactive = v
                    .get("interactive")
                    .and_then(|b| b.as_bool())
                    .unwrap_or_else(|| hub.device_interactive.load(Ordering::SeqCst));
                let rot_frozen = v
                    .get("rotationFrozen")
                    .and_then(|b| b.as_bool())
                    .unwrap_or_else(|| hub.rotation_frozen.load(Ordering::SeqCst));
                hub.screen_power_off.store(off, Ordering::SeqCst);
                hub.device_interactive.store(interactive, Ordering::SeqCst);
                hub.rotation_frozen.store(rot_frozen, Ordering::SeqCst);
                hub.broadcast_text(
                    &json!({
                        "type": "display_power",
                        "off": off,
                        "deviceInteractive": interactive,
                        "rotationFrozen": rot_frozen,
                        "serial": snap.serial,
                        "sessionEpoch": snap.epoch
                    })
                    .to_string(),
                );
            });
    }

    fn restart_video_pump_if_visible(self: &Arc<Self>) {
        if self.shutdown_flag.load(Ordering::SeqCst) || self.current_conn_state() != "connected" {
            return;
        }
        let conflict_paused = self.is_conflict_paused();
        let screen_off = self.screen_power_off.load(Ordering::SeqCst);
        let has_native_overlay = self
            .overlay_proxy
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        let (spawn_epoch, hide_handle) = {
            let mut st = self.stream.lock().unwrap();
            if st.visible_client_count() == 0 {
                if !st.clients.is_empty() || has_native_overlay {
                    st.paused_for_visibility = true;
                    let h = st.pause_upstream_for_hide(screen_off);
                    st.pump_running = false;
                    (None, h)
                } else {
                    st.paused_for_visibility = false;
                    st.stop_upstream_socket();
                    st.pump_running = false;
                    (None, None)
                }
            } else {
                st.stop_upstream_socket();
                st.reset_gop_cache();
                st.pump_running = false;
                st.pump_epoch = st.pump_epoch.wrapping_add(1);
                (
                    self.maybe_start_video_pump_locked(&mut st, conflict_paused),
                    None,
                )
            }
        };
        if hide_handle.is_some() {
            self.finish_hide_pause(hide_handle);
        }
        if let Some(epoch) = spawn_epoch {
            spawn_shared_video_pump(self, epoch);
        }
    }

    fn is_conflict_paused(&self) -> bool {
        self.stream_health.lock().unwrap().is_conflict_paused()
    }

    /// Single pump-admission helper (`P1-17`): EVERY pump start (viewer registration, visibility,
    /// IDR request, recovery, switch) goes through here so a tripped rapid-EOF / competing-owner
    /// circuit breaker (`conflict_paused`) and shutdown are always respected. Only an explicit
    /// user Reconnect (`POST /api/stream/reconnect`) or a session change clears the breaker.
    /// `conflict_paused` must be sampled BEFORE taking the `stream` lock (lock ordering).
    fn maybe_start_video_pump_locked(
        &self,
        st: &mut StreamCoordinator,
        conflict_paused: bool,
    ) -> Option<u64> {
        if conflict_paused
            || self.shutdown_flag.load(Ordering::SeqCst)
            || st.pump_running
            || st.visible_client_count() == 0
        {
            return None;
        }
        st.paused_for_visibility = false;
        st.pending_hide = false;
        st.pump_running = true;
        st.pump_epoch = st.pump_epoch.wrapping_add(1);
        st.reset_gop_cache();
        Some(st.pump_epoch)
    }

    /// Explicit user Reconnect: clears the circuit breaker + persisted conflict and restarts stream.
    fn manual_stream_reconnect(self: &Arc<Self>) {
        *self.conflict_reason.lock().unwrap() = None;
        self.stream_health.lock().unwrap().reset_for_manual_retry();
        self.restart_video_pump_if_visible();
    }

    fn map_deck_lock_error(
        &self,
        target_serial: &str,
        target_hw_serial: &str,
        err: DeckLockAcquireError,
    ) -> SwitchDeviceError {
        match err {
            DeckLockAcquireError::Contended { holder } => {
                if let Some(owner) =
                    find_other_live_deck_owner(target_serial, target_hw_serial, &self.instance_id)
                {
                    return SwitchDeviceError::OwnedByOther {
                        owner_port: owner.port,
                        owner_serial: owner.serial,
                    };
                }
                SwitchDeviceError::Failed(format!(
                    "Device '{}' is currently locked by another Live Deck ({})",
                    target_serial, holder
                ))
            }
            DeckLockAcquireError::Io(e) => SwitchDeviceError::Failed(e),
        }
    }

    /// Transitions to `waiting_for_device` for `failed_serial` ONLY if that exact session is still
    /// active. ALL side effects (cache invalidation, forward reset, pump stop, state change) run
    /// under the transition lock and re-check the session identity AFTER blocking I/O, so an old
    /// phone's drop can never zero a new phone's forward or clobber a committed switch (`P1-12`).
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
        let _transition_guard = self.device_switch_lock.lock().unwrap();
        let still_active = |hub: &Self| {
            let s = hub.session_snapshot();
            s.epoch == expected_session_epoch && s.serial == failed_serial && !s.transitioning
        };
        if self.shutdown_flag.load(Ordering::SeqCst) || !still_active(self) {
            return;
        }
        let expected_fwd_port = *self.video_fwd_port.lock().unwrap();
        invalidate_device_caches_for_port(
            failed_serial,
            (expected_fwd_port > 0).then_some(expected_fwd_port),
        );
        // Re-validate after blocking ADB I/O before mutating any shared state
        if self.shutdown_flag.load(Ordering::SeqCst) || !still_active(self) {
            return;
        }
        *self.caches_invalidated_serial.lock().unwrap() = Some(failed_serial.to_string());
        *self.video_fwd_port.lock().unwrap() = 0;
        *self.conflict_reason.lock().unwrap() = None;
        self.stream_health.lock().unwrap().reset_for_manual_retry();
        self.reset_viewer_first_frame_flags();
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

        if !old_serial.is_empty()
            && let Some(owner) = self.competing_discovery_owner(&old_serial)
        {
            self.pause_for_competing_owner(&old_serial, &owner);
            return false;
        }
        if let Some(owner) = self.competing_discovery_owner(&new_serial) {
            self.pause_for_competing_owner(&new_serial, &owner);
            return false;
        }
        if new_serial != old_serial
            && find_other_live_deck_owner(&new_serial, &target.hw_serial, &self.instance_id)
                .is_some()
        {
            return false;
        }

        // Acquire pending lock extension / fresh lock BEFORE touching the stream, and commit ONLY
        // on reconnect success so failed reconnects never leak kernel locks (`X-BUG-P1-12`).
        let mut pending_ext: Option<PendingDeckLock> = None;
        let mut fresh_lock: Option<DeckLockGuard> = None;
        if old_serial.is_empty() {
            match DeckLockGuard::acquire_for_device(
                &new_serial,
                &target.hw_serial,
                &self.instance_id,
            ) {
                Ok(g) => fresh_lock = Some(g),
                Err(_) => return false,
            }
        } else if new_serial != old_serial {
            let guard = self.deck_lock.lock().unwrap();
            let res = match guard.as_ref() {
                Some(lease) => lease
                    .prepare_extend_for_device(&new_serial, &target.hw_serial, &self.instance_id)
                    .map(|p| pending_ext = Some(p)),
                None => DeckLockGuard::acquire_for_device(
                    &new_serial,
                    &target.hw_serial,
                    &self.instance_id,
                )
                .map(|g| fresh_lock = Some(g)),
            };
            drop(guard);
            if res.is_err() {
                return false;
            }
        }

        let transition_epoch = self.begin_session_transition();
        self.set_conn_state("reconnecting");
        self.broadcast_text(
            &json!({
                "type": "connection_state",
                "state": "reconnecting",
                "serial": new_serial,
                "sessionEpoch": transition_epoch,
                "message": if !old_serial.is_empty() && new_serial != old_serial {
                    format!("Switching to {} ({})…", new_serial, target.transport)
                } else {
                    format!("Connecting to {}…", new_serial)
                }
            })
            .to_string(),
        );
        if !old_serial.is_empty() && new_serial != old_serial {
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
                    "Device {} online — connecting daemon & stream...",
                    new_serial
                ),
            );
        }

        // Skip redundant cache invalidation when `enter_waiting_for_device` already cleared caches for `new_serial`
        let already_invalidated = {
            let guard = self.caches_invalidated_serial.lock().unwrap();
            guard.as_deref() == Some(new_serial.as_str())
        };
        if !already_invalidated {
            invalidate_device_caches(&new_serial);
            *self.caches_invalidated_serial.lock().unwrap() = Some(new_serial.clone());
        }
        let mut client = match DaemonClient::connect_or_spawn(Some(&new_serial), self.privilege) {
            Ok(c) => c,
            Err(e) => {
                let reverted_epoch = self.abort_session_transition();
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
                        "sessionEpoch": reverted_epoch,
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
                self.abort_session_transition();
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
        let interactive = info_v
            .get("interactive")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let rot_frozen = info_v
            .get("rotationFrozen")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let migrated_ctrl = {
            let mut ctrl = self.control.lock().unwrap();
            match migrate_or_reset_control_gate(
                &old_serial,
                &old_hw_serial,
                &new_serial,
                &hw_serial,
                &ctrl,
                std::process::id(),
            ) {
                Ok(next_ctrl) => {
                    *ctrl = next_ctrl.clone();
                    next_ctrl
                }
                Err(e) => {
                    drop(ctrl);
                    self.abort_session_transition();
                    self.set_conn_state("waiting_for_device");
                    self.push_log("error", format!("Failed persisting control gate: {}", e));
                    return false;
                }
            }
        };

        let (_, new_session_epoch) =
            self.commit_device_identity(&new_serial, &hw_serial, &model, &rom, &android_version);
        if let Some(lock) = fresh_lock {
            *self.deck_lock.lock().unwrap() = Some(lock);
        } else if let Some(ext) = pending_ext
            && let Some(lease) = self.deck_lock.lock().unwrap().as_mut()
        {
            lease.commit_extension(ext);
        }
        *self.video_fwd_port.lock().unwrap() = new_fwd_port;
        *self.caches_invalidated_serial.lock().unwrap() = None;
        *self.conflict_reason.lock().unwrap() = None;
        self.stream_health.lock().unwrap().reset_for_manual_retry();
        self.screen_power_off.store(screen_off, Ordering::SeqCst);
        self.device_interactive.store(interactive, Ordering::SeqCst);
        self.rotation_frozen.store(rot_frozen, Ordering::SeqCst);
        *self.xray_state.lock().unwrap() = None;
        self.update_discovery_for_serial_switch(&old_serial, &new_serial, &hw_serial);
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
                "hostOs": host_os_name(),
                "sessionEpoch": new_session_epoch,
                "screenW": w.max(1),
                "screenH": h.max(1),
                "rotation": rot,
                "screenPowerOff": screen_off,
                "deviceInteractive": interactive,
                "rotationFrozen": rot_frozen,
                "conflict": Value::Null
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
                "off": screen_off,
                "deviceInteractive": interactive,
                "rotationFrozen": rot_frozen,
                "serial": new_serial,
                "sessionEpoch": new_session_epoch
            })
            .to_string(),
        );
        self.push_log(
            "info",
            format!("Connected to {} ({} · {})", new_serial, model, transport),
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
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return Err(SwitchDeviceError::Failed(
                "Live Deck is shutting down; device switch refused".into(),
            ));
        }
        let old_serial = self.active_serial();
        let old_hw_serial = self.active_hw_serial();
        let was_connected = !old_serial.is_empty() && self.current_conn_state() == "connected";

        let devices_list = list_adb_devices_detailed(true).unwrap_or_default();
        let dev_entry = devices_list.iter().find(|d| d.serial == target_serial);
        let target_hw_serial = dev_entry.map(|d| d.hw_serial.clone()).unwrap_or_default();
        let same_physical = !old_serial.is_empty()
            && is_same_physical_device(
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

        // Acquire pending kernel-held physical-identity lease for target BEFORE touching daemons;
        // committed ONLY on switch success so failed switches NEVER leak locks (`X-BUG-P1-12`).
        let mut pending_ext: Option<PendingDeckLock> = None;
        let mut next_lock: Option<DeckLockGuard> = None;
        if old_serial == target_serial {
            // already locked
        } else if same_physical {
            let guard = self.deck_lock.lock().unwrap();
            let res = match guard.as_ref() {
                Some(lease) => lease
                    .prepare_extend_for_device(target_serial, &target_hw_serial, &self.instance_id)
                    .map(|p| pending_ext = Some(p)),
                None => DeckLockGuard::acquire_for_device(
                    target_serial,
                    &target_hw_serial,
                    &self.instance_id,
                )
                .map(|g| next_lock = Some(g)),
            };
            drop(guard);
            if let Err(e) = res {
                return Err(self.map_deck_lock_error(target_serial, &target_hw_serial, e));
            }
        } else {
            match DeckLockGuard::acquire_for_device(
                target_serial,
                &target_hw_serial,
                &self.instance_id,
            ) {
                Ok(g) => next_lock = Some(g),
                Err(e) => {
                    return Err(self.map_deck_lock_error(target_serial, &target_hw_serial, e));
                }
            }
        }

        // Probe target B BEFORE waking A or interrupting A's live session (`X-BUG-P1-11`)!
        let mut client = match DaemonClient::connect_or_spawn(Some(target_serial), self.privilege) {
            Ok(c) => c,
            Err(e) => {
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

        // Target B is confirmed ready — now drain in-flight operations on A cleanly
        let switching_epoch = self.begin_session_transition();
        self.stop_video_pump_cleanly();
        *self.xray_state.lock().unwrap() = None;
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

        // X-P2-11: If a human touch drag was active on A when switching, emit `touch cancel` to A
        if let Some((ptr_serial, px, py)) = self.active_touch_pointer.lock().unwrap().take()
            && !old_serial.is_empty()
            && ptr_serial == old_serial
            && let Ok(mut old_c) = DaemonClient::connect_or_spawn(Some(&old_serial), self.privilege)
        {
            let _ =
                old_c.request_with_timeout(&format!("touch\tcancel\t{:.1}\t{:.1}", px, py), 500);
        }

        // Restore physical screen power on A ONLY after B is verified and drained, when switching to a different phone (`X-BUG-P1-11`)
        if !old_serial.is_empty()
            && !same_physical
            && self.screen_power_off.load(Ordering::SeqCst)
            && let Ok(mut old_client) =
                DaemonClient::connect_or_spawn(Some(&old_serial), self.privilege)
            && let Ok(ack) = old_client.request_with_timeout("screen_power\ton", 2000)
            && check_agent_ok(&ack).is_ok()
        {
            self.screen_power_off.store(false, Ordering::SeqCst);
        }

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
        let interactive = info_v
            .get("interactive")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let rot_frozen = info_v
            .get("rotationFrozen")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let migrated_ctrl = {
            let mut ctrl = self.control.lock().unwrap();
            match migrate_or_reset_control_gate(
                &old_serial,
                &old_hw_serial,
                target_serial,
                &hw_serial,
                &ctrl,
                std::process::id(),
            ) {
                Ok(next_ctrl) => {
                    *ctrl = next_ctrl.clone();
                    next_ctrl
                }
                Err(e) => {
                    drop(ctrl);
                    let reverted_epoch = self.abort_session_transition();
                    let restored_state = if was_connected {
                        "connected"
                    } else {
                        "waiting_for_device"
                    };
                    self.set_conn_state(restored_state);
                    // Broadcast current display_power + connection_state cleanly on rollback (`X-BUG-P1-11`)
                    self.broadcast_text(
                        &json!({
                            "type": "display_power",
                            "off": self.screen_power_off.load(Ordering::SeqCst),
                            "deviceInteractive": self.device_interactive.load(Ordering::SeqCst),
                            "rotationFrozen": self.rotation_frozen.load(Ordering::SeqCst),
                            "serial": old_serial,
                            "sessionEpoch": reverted_epoch
                        })
                        .to_string(),
                    );
                    self.broadcast_text(
                        &json!({
                            "type": "connection_state",
                            "state": restored_state,
                            "serial": old_serial,
                            "sessionEpoch": reverted_epoch,
                            "message": ""
                        })
                        .to_string(),
                    );
                    if was_connected {
                        self.restart_video_pump_if_visible();
                    }
                    self.push_log("error", format!("Failed migrating control gate: {}", e));
                    return Err(SwitchDeviceError::Failed(e));
                }
            }
        };

        let (_, final_epoch) =
            self.commit_device_identity(target_serial, &hw_serial, &model, &rom, &android_version);
        let old_fwd_port =
            std::mem::replace(&mut *self.video_fwd_port.lock().unwrap(), new_fwd_port);
        if !old_serial.is_empty() && old_serial != target_serial && old_fwd_port > 0 {
            // The previous phone's video forward belongs to this deck only; drop it (command
            // forward stays for headless CLI/MCP use).
            remove_owned_video_forward(&old_serial, old_fwd_port);
        }
        *self.caches_invalidated_serial.lock().unwrap() = None;
        *self.conflict_reason.lock().unwrap() = None;
        self.stream_health.lock().unwrap().reset_for_manual_retry();
        self.screen_power_off.store(screen_off, Ordering::SeqCst);
        self.device_interactive.store(interactive, Ordering::SeqCst);
        self.rotation_frozen.store(rot_frozen, Ordering::SeqCst);
        if let Some(lock) = next_lock {
            // Replacing the lease releases the previous phone's kernel locks
            *self.deck_lock.lock().unwrap() = Some(lock);
        } else if let Some(ext) = pending_ext
            && let Some(lease) = self.deck_lock.lock().unwrap().as_mut()
        {
            lease.commit_extension(ext);
        }
        self.update_discovery_for_serial_switch(&old_serial, target_serial, &hw_serial);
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
            "hostOs": host_os_name(),
            "sessionEpoch": final_epoch,
            "screenW": w.max(1),
            "screenH": h.max(1),
            "rotation": rot,
            "screenPowerOff": screen_off,
            "deviceInteractive": interactive,
            "rotationFrozen": rot_frozen,
            "conflict": Value::Null,
            "connState": "connected"
        });
        self.broadcast_text(&info_msg.to_string());
        self.broadcast_text(
            &json!({
                "type": "display_power",
                "off": screen_off,
                "deviceInteractive": interactive,
                "rotationFrozen": rot_frozen,
                "serial": target_serial,
                "sessionEpoch": final_epoch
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
            "screenPowerOff": screen_off,
            "deviceInteractive": interactive,
            "rotationFrozen": rot_frozen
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
        // Any authenticated `/ws` connect immediately cancels pending reload-grace / idle-shutdown timers (`X-P0-02` / `X-BUG-P1-08`)
        self.had_viewer.store(true, Ordering::SeqCst);
        self.viewer_grace_gen.fetch_add(1, Ordering::SeqCst);
        self.viewer_renderers
            .lock()
            .unwrap()
            .entry(client.id)
            .or_default();

        let connected = self.current_conn_state() == "connected";
        let conflict_paused = self.is_conflict_paused();
        let spawn_epoch = {
            let mut st = self.stream.lock().unwrap();
            st.clients.push(Arc::clone(&client));
            if !connected {
                None
            } else if st.pump_running {
                st.paused_for_visibility = false;
                st.pending_hide = false;
                let hydrated_full_gop = st.hydrate_client(&client);
                if !hydrated_full_gop {
                    st.send_idr_request();
                }
                None
            } else {
                // Registration NEVER resets the rapid-EOF breaker (`P1-17`)
                self.maybe_start_video_pump_locked(&mut st, conflict_paused)
            }
        };
        if let Some(epoch) = spawn_epoch {
            spawn_shared_video_pump(self, epoch);
        }
    }

    fn remove_ws_client(self: &Arc<Self>, id: u64) {
        self.viewer_renderers.lock().unwrap().remove(&id);
        let screen_off = self.screen_power_off.load(Ordering::SeqCst);
        let has_native_overlay = self
            .overlay_proxy
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);

        let mut hide_handle = None;
        let mut schedule_browser_grace = false;
        {
            let mut st = self.stream.lock().unwrap();
            st.clients.retain(|c| c.id != id);
            let remaining = st.clients.len();
            let visible = st.visible_client_count();
            if visible > 0 {
                // Another visible viewer remains active
            } else if remaining > 0 {
                // Connected-but-hidden (`clients > 0 && visible == 0`): send `'P'` hide-pause (`X-BUG-P1-08`)
                st.paused_for_visibility = true;
                hide_handle = st.pause_upstream_for_hide(screen_off);
            } else if has_native_overlay {
                // Native overlay window still manages lifecycle (`on_close` restores display at t=0)
                st.paused_for_visibility = true;
                hide_handle = st.pause_upstream_for_hide(screen_off);
            } else if !self.shutdown_flag.load(Ordering::SeqCst) {
                // Browser fallback / `--no-open` dropped to 0 clients (`X-P0-02` / `X-BUG-P1-08`):
                // Preserve `user` lock and screen-off state across the 4s reload grace window
                // (zero F5 flicker, zero premature agent release, zero `'P'`).
                schedule_browser_grace = true;
            }
        }

        if hide_handle.is_some() {
            self.finish_hide_pause(hide_handle);
        }
        if schedule_browser_grace {
            self.spawn_browser_reload_grace_timer();
        }
    }

    /// 4s browser reload grace timer + secondary 12s idle shutdown (`X-P0-02` / `X-BUG-P1-08`).
    fn spawn_browser_reload_grace_timer(self: &Arc<Self>) {
        let my_gen = self.viewer_grace_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let hub = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("droiddom-reload-grace".into())
            .spawn(move || {
                let sleep_interruptible = |dur: Duration| -> bool {
                    let deadline = Instant::now() + dur;
                    while Instant::now() < deadline {
                        if hub.shutdown_flag.load(Ordering::SeqCst)
                            || hub.viewer_grace_gen.load(Ordering::SeqCst) != my_gen
                        {
                            return false;
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        thread::sleep(rem.min(Duration::from_millis(100)));
                    }
                    !hub.shutdown_flag.load(Ordering::SeqCst)
                        && hub.viewer_grace_gen.load(Ordering::SeqCst) == my_gen
                };

                if !sleep_interruptible(BROWSER_RELOAD_GRACE) {
                    return;
                }

                let client_count = hub.stream.lock().unwrap().clients.len();
                let has_native_overlay = hub
                    .overlay_proxy
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false);
                let decision = evaluate_reload_grace_expiry(
                    hub.viewer_grace_gen.load(Ordering::SeqCst) == my_gen,
                    hub.shutdown_flag.load(Ordering::SeqCst),
                    client_count,
                    hub.auto_open_window,
                    hub.had_viewer.load(Ordering::SeqCst),
                    has_native_overlay,
                );
                if decision == ReloadGraceAction::Cancelled {
                    return;
                }

                // Grace expired with STILL 0 viewers: stop upstream WITHOUT `'P'`, restore physical
                // display via command channel if screen_power_off, and release `user -> agent`
                // (NEVER releasing `handoff`!).
                {
                    let mut st = hub.stream.lock().unwrap();
                    if !st.clients.is_empty()
                        || hub.viewer_grace_gen.load(Ordering::SeqCst) != my_gen
                    {
                        return;
                    }
                    st.paused_for_visibility = false;
                    st.pump_epoch = st.pump_epoch.wrapping_add(1);
                    st.pump_running = false;
                    st.stop_upstream_socket();
                    st.reset_gop_cache();
                }

                let snap = hub.session_snapshot();
                if hub.screen_power_off.load(Ordering::SeqCst)
                    && !snap.serial.is_empty()
                    && hub.current_conn_state() == "connected"
                    && let Ok(mut c) =
                        DaemonClient::connect_or_spawn(Some(&snap.serial), hub.privilege)
                    && let Ok(ack) = c.request_with_timeout("screen_power\ton", 2500)
                    && check_agent_ok(&ack).is_ok()
                {
                    hub.screen_power_off.store(false, Ordering::SeqCst);
                }

                let released_user = {
                    let mut ctrl = hub.control.lock().unwrap();
                    if ctrl.mode == "user" {
                        let next = ControlState::default_agent();
                        if snap.serial.is_empty()
                            || persist_control_gate_state(&snap.serial, &snap.hw_serial, &next)
                                .is_ok()
                        {
                            *ctrl = next;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if released_user {
                    hub.push_log(
                        "info",
                        "All browser viewers disconnected (4s reload grace elapsed) — restored display and returned control to agent.",
                    );
                }

                if decision == ReloadGraceAction::CleanupAndScheduleIdleShutdown {
                    if !sleep_interruptible(BROWSER_IDLE_SHUTDOWN_DELAY) {
                        return;
                    }
                    let still_empty = hub.stream.lock().unwrap().clients.is_empty();
                    let still_browser = hub
                        .overlay_proxy
                        .lock()
                        .map(|g| g.is_none())
                        .unwrap_or(true);
                    if still_empty
                        && still_browser
                        && hub.viewer_grace_gen.load(Ordering::SeqCst) == my_gen
                    {
                        hub.graceful_shutdown(false);
                    }
                }
            });
    }

    fn set_client_visibility(self: &Arc<Self>, id: u64, visible: bool) {
        let connected = self.current_conn_state() == "connected";
        let conflict_paused = self.is_conflict_paused();
        let screen_off = self.screen_power_off.load(Ordering::SeqCst);
        let mut hide_handle = None;
        let mut sync_power = false;
        let spawn_epoch = {
            let mut st = self.stream.lock().unwrap();
            let Some(client) = st.clients.iter().find(|c| c.id == id).cloned() else {
                return;
            };
            let was_paused = st.paused_for_visibility;
            client.set_visible(visible);
            let vis_count = st.visible_client_count();
            if vis_count == 0 {
                // True 0% Android encode + 0% desktop decode while all viewers are minimized/hidden
                // (`R2-P1-05`); half-close `'P'` + `stream_pause` keeps Screen-Off Mirroring alive (`X-BUG-P1-09`).
                st.paused_for_visibility = true;
                hide_handle = st.pause_upstream_for_hide(screen_off);
                None
            } else if visible && connected {
                if was_paused {
                    sync_power = true;
                }
                if st.pump_running {
                    st.paused_for_visibility = false;
                    st.pending_hide = false;
                    let hydrated_full_gop = st.hydrate_client(&client);
                    if !hydrated_full_gop {
                        st.send_idr_request();
                    }
                    None
                } else {
                    self.maybe_start_video_pump_locked(&mut st, conflict_paused)
                }
            } else {
                None
            }
        };
        if hide_handle.is_some() {
            self.finish_hide_pause(hide_handle);
        }
        if sync_power {
            self.sync_live_device_power_state_async();
        }
        if let Some(epoch) = spawn_epoch {
            spawn_shared_video_pump(self, epoch);
        }
    }

    fn request_upstream_idr(self: &Arc<Self>) {
        if self.current_conn_state() != "connected" {
            return;
        }
        let conflict_paused = self.is_conflict_paused();
        let spawn_epoch = {
            let mut st = self.stream.lock().unwrap();
            if st.pump_running {
                st.send_idr_request();
                None
            } else {
                self.maybe_start_video_pump_locked(&mut st, conflict_paused)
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

    /// Serialized shutdown barrier (`P1-2`/`P1-13`): exactly ONE caller runs cleanup while any
    /// concurrent caller (Tao `on_close`, `/api/shutdown`, watchdog) waits for it. Order:
    /// reject new operations -> drain in-flight switches (transition lock) and device leases
    /// (session write lock) -> restore display power -> control gate -> discovery -> close
    /// viewers/upstream -> remove ONLY this deck's video `adb forward` (the command forward stays
    /// for headless CLI/MCP) -> release the kernel deck lease LAST.
    /// Returns whether the physical display is confirmed on (or was never turned off).
    fn graceful_shutdown(&self, user_initiated_close: bool) -> bool {
        {
            let (lock, cvar) = &self.cleanup_state;
            let mut phase = lock.lock().unwrap();
            match *phase {
                CleanupPhase::Done => {
                    return self.display_restored_on_shutdown.load(Ordering::SeqCst);
                }
                CleanupPhase::InProgress => {
                    while *phase != CleanupPhase::Done {
                        phase = cvar.wait(phase).unwrap();
                    }
                    return self.display_restored_on_shutdown.load(Ordering::SeqCst);
                }
                CleanupPhase::Running => {
                    *phase = CleanupPhase::InProgress;
                }
            }
        }

        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.viewer_grace_gen.fetch_add(1, Ordering::SeqCst);
        // Drain/block concurrent switches & hot-plug transitions, then in-flight device leases.
        let transition_guard = self.device_switch_lock.lock().unwrap();
        self.begin_session_transition();
        let snap = self.session_snapshot();
        let serial = snap.serial;
        let hw_serial = snap.hw_serial;

        let mut display_restored = true;
        if !serial.is_empty() && self.screen_power_off.load(Ordering::SeqCst) {
            display_restored = DaemonClient::connect_or_spawn(Some(&serial), self.privilege)
                .and_then(|mut client| client.request_with_timeout("screen_power\ton", 2500))
                .and_then(|ack| check_agent_ok(&ack).map(|_| ()))
                .is_ok();
            if display_restored {
                self.screen_power_off.store(false, Ordering::SeqCst);
            }
        }
        // X-UX-P1-10: thaw rotation on graceful shutdown if DroidDOM locked it
        if !serial.is_empty()
            && self.rotation_frozen.load(Ordering::SeqCst)
            && let Ok(mut client) = DaemonClient::connect_or_spawn(Some(&serial), self.privilege)
            && client
                .request_with_timeout("rotate\tauto", 1500)
                .and_then(|ack| check_agent_ok(&ack).map(|_| ()))
                .is_ok()
        {
            self.rotation_frozen.store(false, Ordering::SeqCst);
        }
        self.display_restored_on_shutdown
            .store(display_restored, Ordering::SeqCst);

        let handoff_reason_if_active: Option<String> = if serial.is_empty() {
            None
        } else {
            let mut ctrl = self.control.lock().unwrap();
            if ctrl.mode == "user" {
                if user_initiated_close {
                    // Explicit human release (window close) returns control to the agent
                    *ctrl = ControlState::default_agent();
                } else {
                    // Agent / watchdog / crash-style close: preserve the human takeover gate
                    // until the user explicitly resumes (`P0-07`); detach it from this PID.
                    ctrl.owner_pid = 0;
                }
                let _ = persist_control_gate_state(&serial, &hw_serial, &ctrl);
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
        if user_initiated_close && !serial.is_empty() {
            mark_user_dismissed_with_owner(&serial, self.owner_parent_pid.unwrap_or(0));
        }
        if !serial.is_empty() {
            remove_discovery_if_owned(&serial, &self.instance_id);
        }
        let clients_to_close = {
            let mut st = self.stream.lock().unwrap();
            st.pump_epoch = st.pump_epoch.wrapping_add(1);
            st.pump_running = false;
            st.stop_upstream_socket();
            std::mem::take(&mut st.clients)
        };
        for c in clients_to_close {
            c.close();
        }
        let video_port = std::mem::take(&mut *self.video_fwd_port.lock().unwrap());
        if !serial.is_empty() && video_port > 0 {
            remove_owned_video_forward(&serial, video_port);
        }
        // Unblock listener.incoming() cleanly
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(120),
        );
        drop(transition_guard);
        // Release the kernel-held physical-device lease LAST
        if let Ok(mut lock) = self.deck_lock.lock() {
            lock.take();
        }

        let (lock, cvar) = &self.cleanup_state;
        *lock.lock().unwrap() = CleanupPhase::Done;
        cvar.notify_all();
        display_restored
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
                // Delayed `hw_serial` discovery (`X-BUG-P1-12`): acquire the physical `hw` lock
                // under `device_switch_lock` BEFORE publishing `hw_serial`, and handle contention
                // cleanly instead of discarding lock failure with `let _ =`!
                if !active_serial.is_empty()
                    && let Some(cur_dev) = devices.iter().find(|d| d.serial == active_serial)
                {
                    if !cur_dev.hw_serial.is_empty() && hub.active_hw_serial().is_empty() {
                        let mut conflict_owner: Option<LiveDiscoveryRecord> = None;
                        let mut lock_contended_holder: Option<String> = None;
                        {
                            let _switch_guard = hub.device_switch_lock.lock().unwrap();
                            let snap = hub.session_snapshot();
                            if snap.epoch == polled_epoch
                                && snap.serial == active_serial
                                && snap.hw_serial.is_empty()
                                && !snap.transitioning
                            {
                                let pending_res = {
                                    let guard = hub.deck_lock.lock().unwrap();
                                    match guard.as_ref() {
                                        Some(lease) => lease.prepare_extend_for_device(
                                            &active_serial,
                                            &cur_dev.hw_serial,
                                            &hub.instance_id,
                                        ),
                                        None => Ok(PendingDeckLock {
                                            locks: Vec::new(),
                                            keys: Vec::new(),
                                        }),
                                    }
                                };
                                match pending_res {
                                    Ok(pending) => {
                                        if let Some(lease) = hub.deck_lock.lock().unwrap().as_mut()
                                        {
                                            lease.commit_extension(pending);
                                        }
                                        {
                                            let mut st = hub
                                                .session
                                                .0
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            if st.ident.serial == active_serial
                                                && st.ident.hw_serial.is_empty()
                                            {
                                                st.ident.hw_serial = cur_dev.hw_serial.clone();
                                            }
                                        }
                                        hub.update_discovery_for_serial_switch(
                                            &active_serial,
                                            &active_serial,
                                            &cur_dev.hw_serial,
                                        );
                                    }
                                    Err(DeckLockAcquireError::Contended { holder }) => {
                                        conflict_owner = find_other_live_deck_owner(
                                            &active_serial,
                                            &cur_dev.hw_serial,
                                            &hub.instance_id,
                                        );
                                        lock_contended_holder = Some(holder);
                                    }
                                    Err(DeckLockAcquireError::Io(e)) => {
                                        hub.push_log(
                                            "warn",
                                            format!(
                                                "Failed extending physical lock for {}: {}",
                                                active_serial, e
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        if let Some(owner) = conflict_owner {
                            hub.pause_for_competing_owner(&active_serial, &owner);
                        } else if let Some(holder) = lock_contended_holder {
                            hub.stop_video_pump_cleanly();
                            let msg = format!(
                                "Physical device {} is already owned by another Live Deck ({}). Close the other window or click Reconnect to retry.",
                                active_serial, holder
                            );
                            *hub.conflict_reason.lock().unwrap() = Some(StreamConflictInfo {
                                kind: "competing_owner".into(),
                                message: msg.clone(),
                                owner_port: None,
                                owner_serial: Some(active_serial.clone()),
                            });
                            if hub.stream_health.lock().unwrap().mark_conflict_paused() {
                                hub.push_log("warn", msg.clone());
                                hub.broadcast_text(
                                    &json!({
                                        "type": "stream_error",
                                        "error": "STREAM_CONFLICT",
                                        "kind": "competing_owner",
                                        "message": msg
                                    })
                                    .to_string(),
                                );
                            }
                        }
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

                if !active_serial.is_empty()
                    && let Some(owner) = hub.competing_discovery_owner(&active_serial)
                {
                    hub.pause_for_competing_owner(&active_serial, &owner);
                } else if conn_state == "connected" && !active_serial.is_empty() {
                    // Keep hotplug unplug/offline detection active EVEN while `conflict_paused` (`X-UX-P1-02`)!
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
                } else if conn_state == "waiting_for_device" {
                    let target = if active_serial.is_empty() {
                        // X-P2-01: 0-device startup automatically attaches to the first unowned online device
                        devices
                            .iter()
                            .find(|d| {
                                d.state == "device"
                                    && find_other_live_deck_owner(
                                        &d.serial,
                                        &d.hw_serial,
                                        &hub.instance_id,
                                    )
                                    .is_none()
                            })
                            .cloned()
                    } else {
                        find_recovery_target(&devices, &active_serial, &active_hw_serial)
                    };
                    if let Some(target) = target {
                        hub.attempt_hotplug_reconnect(&target);
                    }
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

/// Guard preventing `u32 -> i32` wraparound (`u32::MAX` becoming `kill(-1, 0)`) on Unix (`X-P2-19`).
#[cfg(any(unix, test))]
fn is_valid_unix_pid(pid: u32) -> bool {
    pid > 0 && pid <= i32::MAX as u32
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    if !is_valid_unix_pid(pid) {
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

/// Private per-user state dir (`0700` on Unix) holding discovery, gate, dismissed and lock files
/// so other local users can never read a deck's bearer token or tamper with control gates (`P0-03`).
fn deck_state_dir() -> PathBuf {
    let dir = crate::adb::private_state_dir();
    ensure_private_dir(&dir);
    dir
}

pub fn live_port_discovery_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    deck_state_dir().join(format!("live_{}.port", safe))
}

pub fn control_gate_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    deck_state_dir().join(format!("gate_{}.json", safe))
}

pub fn control_gate_hw_file(hw_serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(hw_serial);
    deck_state_dir().join(format!("gate_hw_{}.json", safe))
}

fn control_gate_primary_file(serial: &str, hw_serial: &str) -> PathBuf {
    let hw = hw_serial.trim();
    if !hw.is_empty() {
        control_gate_hw_file(hw)
    } else {
        control_gate_file(serial)
    }
}

fn any_hw_gate_or_discovery_exists() -> bool {
    let Ok(entries) = fs::read_dir(deck_state_dir()) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if (s.starts_with("gate_hw_") && s.ends_with(".json")) || is_discovery_file_name(&s) {
            return true;
        }
    }
    false
}

/// Resolves verified physical `hw_serial` for `serial` using active discovery records first (0ms),
/// then `adb::resolve_hw_serial_cached_or_probe` (`X-P0-04`).
fn resolve_hw_serial_for_gate(serial: &str) -> Option<String> {
    if let Some(rec) = read_discovery_record(serial)
        && !rec.hw_serial.trim().is_empty()
    {
        return Some(rec.hw_serial);
    }
    if let Some(hw) = resolve_hw_serial_cached_or_probe(serial)
        && !hw.trim().is_empty()
    {
        return Some(hw);
    }
    None
}

/// Locates an alive Live Deck owning `serial` OR the same physical `hw_serial` across USB↔Wi-Fi
/// transport aliases (`X-P0-04`).
fn find_discovery_for_device(serial: &str, hw_serial: Option<&str>) -> Option<LiveDiscoveryRecord> {
    if let Some(rec) = read_discovery_record(serial) {
        return Some(rec);
    }
    let hw = hw_serial.map(str::trim).filter(|s| !s.is_empty())?;
    for rec in list_all_discovery_records() {
        if rec.pid > 0 && !is_pid_alive(rec.pid) {
            continue;
        }
        if !rec.hw_serial.is_empty() && rec.hw_serial == hw {
            return Some(rec);
        }
        if rec.hw_serial.is_empty()
            && let Ok(val) = probe_hub_control_gate(&rec, 150)
            && val
                .get("hwSerial")
                .and_then(|s| s.as_str())
                .is_some_and(|h| !h.is_empty() && h == hw)
        {
            return Some(rec);
        }
    }
    None
}

fn user_dismissed_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    deck_state_dir().join(format!("dismissed_{}.flag", safe))
}

fn live_stderr_log_file(serial: &str) -> PathBuf {
    let safe = sanitize_serial_for_filename(serial);
    deck_state_dir().join(format!("live_{}.log", safe))
}

fn is_discovery_file_name(name: &str) -> bool {
    name.starts_with("live_") && name.ends_with(".port")
}

/// Every parseable discovery record in the private state dir (any serial / transport).
fn list_all_discovery_records() -> Vec<LiveDiscoveryRecord> {
    let Ok(entries) = fs::read_dir(deck_state_dir()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_discovery_file_name(&name.to_string_lossy()) {
            continue;
        }
        let Ok(txt) = fs::read_to_string(entry.path()) else {
            continue;
        };
        if let Ok(rec) = serde_json::from_str::<LiveDiscoveryRecord>(txt.trim()) {
            out.push(rec);
        }
    }
    out
}

/// Locates a live deck by its immutable `instance_id` across ALL discovery files — finds decks
/// that migrated USB <-> Wi-Fi after the caller recorded their original serial (`P0-07`).
fn find_discovery_by_instance(instance_id: &str) -> Option<LiveDiscoveryRecord> {
    if instance_id.is_empty() {
        return None;
    }
    list_all_discovery_records()
        .into_iter()
        .find(|rec| ct_eq(&rec.instance_id, instance_id) && (rec.pid == 0 || is_pid_alive(rec.pid)))
}

/// Removes ONE host video forward (`tcp:<port>` -> device video socket) owned by this deck,
/// leaving the command forward intact for headless CLI/MCP use (`P1-13`).
fn remove_owned_video_forward(serial: &str, port: u16) {
    if port == 0 || validate_serial(serial).is_err() {
        return;
    }
    let spec = format!("tcp:{}", port);
    if crate::adb_ops::run_adb_timeout(&["-s", serial, "forward", "--remove", &spec], 1500).is_err()
    {
        let _ = crate::adb_ops::run_adb_timeout(&["forward", "--remove", &spec], 1500);
    }
}

fn mark_user_dismissed_with_owner(serial: &str, owner_pid: u32) {
    let rec = UserDismissedRecord {
        owner_pid,
        since_epoch_ms: now_epoch_ms(),
    };
    if let Ok(payload) = serde_json::to_string(&rec) {
        let path = user_dismissed_file(serial);
        let _ = atomic_write_file(&path, payload.as_bytes());
        set_owner_only_permissions(&path);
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
    list_all_discovery_records().into_iter().find(|rec| {
        rec.port == port && rec.serial != target_serial && (rec.pid == 0 || is_pid_alive(rec.pid))
    })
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
    for rec in list_all_discovery_records() {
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

/// Asks another deck to raise its window and reports `(focused, native_window)` truthfully (`P1-37` / `X-BUG-P1-18`).
fn probe_existing_live_deck_attention(rec: &LiveDiscoveryRecord) -> (bool, bool) {
    tiny_http_post_auth(rec.port, "/api/attention", Some(&rec.token), "{}", 400)
        .ok()
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
        .map(|v| {
            let focused = v.get("focused").and_then(|b| b.as_bool()).unwrap_or(false);
            let native_window = v
                .get("nativeWindow")
                .and_then(|b| b.as_bool())
                .unwrap_or(focused);
            (focused, native_window)
        })
        .unwrap_or((false, false))
}

/// Asks another deck to raise its window. Returns the REAL outcome (`P1-37`): `focused` is
/// `false` when that hub has no native window (browser fallback / `--no-open`).
fn focus_existing_live_deck(rec: &LiveDiscoveryRecord) -> bool {
    probe_existing_live_deck_attention(rec).0
}

/// Mints a one-time bootstrap URL from another (same-user) deck via its token-authenticated
/// `/api/boot-url` route. Plain `/` without a nonce or session cookie is `403` (`P0-03`).
fn request_boot_url_from(rec: &LiveDiscoveryRecord) -> Option<String> {
    let body = tiny_http_post_auth(rec.port, "/api/boot-url", Some(&rec.token), "{}", 400).ok()?;
    serde_json::from_str::<Value>(&body)
        .ok()?
        .get("url")
        .and_then(|u| u.as_str())
        .filter(|u| u.starts_with("http://127.0.0.1:"))
        .map(String::from)
}

fn persist_control_gate_at(path: &Path, state: &ControlState) -> Result<(), String> {
    if state.mode == "agent" {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "Failed removing control gate file '{}': {}",
                path.display(),
                e
            )),
        }
    } else {
        let payload = serde_json::to_string(state)
            .map_err(|e| format!("Failed serializing control gate: {}", e))?;
        atomic_write_file(path, payload.as_bytes())?;
        set_owner_only_permissions(path);
        // Verify on-disk readability before returning Ok (`X-BUG-P1-15`)
        let readback = fs::read_to_string(path).map_err(|e| {
            format!(
                "Failed verifying persisted control gate '{}': {}",
                path.display(),
                e
            )
        })?;
        if readback.trim().is_empty() {
            return Err(format!(
                "Persisted control gate '{}' is empty after write",
                path.display()
            ));
        }
        Ok(())
    }
}

/// Fail-closed control-gate persistence (`X-P0-04` + `X-BUG-P1-15`):
/// Keys authoritative gate files by verified physical `hw_serial` (`gate_hw_<hw>.json`), falling
/// back to `gate_<serial>.json` when `hw_serial` is unknown. Writes & verifies disk FIRST before
/// cleaning up any legacy per-serial alias file.
fn persist_control_gate_state(
    serial: &str,
    hw_serial: &str,
    state: &ControlState,
) -> Result<(), String> {
    let primary = control_gate_primary_file(serial, hw_serial);
    let serial_alias = control_gate_file(serial);
    if state.mode == "agent" {
        persist_control_gate_at(&primary, state)?;
        if serial_alias != primary {
            persist_control_gate_at(&serial_alias, state)?;
        }
        Ok(())
    } else {
        persist_control_gate_at(&primary, state)?;
        if serial_alias != primary {
            let _ = fs::remove_file(&serial_alias);
        }
        Ok(())
    }
}

/// Pure reconciliation helper (unit-testable with injected PID liveness predicate).
/// A human `user` takeover gate is PRESERVED when its owning deck process dies (agent close,
/// watchdog, crash): it is only detached from the dead PID (`owner_pid = 0`) and stays active
/// until the user explicitly resumes (`P0-07`). Returns `(state, changed)`.
fn reconcile_gate_state_with<F>(mut state: ControlState, pid_alive: F) -> (ControlState, bool)
where
    F: Fn(u32) -> bool,
{
    match state.mode.as_str() {
        "user" => {
            if state.owner_pid > 0 && !pid_alive(state.owner_pid) {
                state.owner_pid = 0;
                return (state, true);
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

fn load_and_reconcile_gate_at(gate_path: &Path) -> Option<ControlState> {
    let raw = fs::read_to_string(gate_path).ok()?;
    let Ok(parsed) = serde_json::from_str::<ControlState>(&raw) else {
        let _ = fs::remove_file(gate_path);
        return None;
    };
    let (reconciled, changed) = reconcile_gate_state_with(parsed, is_pid_alive);
    if changed {
        let _ = persist_control_gate_at(gate_path, &reconciled);
    }
    Some(reconciled)
}

/// Loads & reconciles the authoritative persisted control gate checking `gate_hw_<hw_serial>.json`
/// FIRST and falling back to `gate_<serial>.json` (`X-P0-04`).
fn load_and_reconcile_persisted_gate_for(serial: &str, hw_serial: &str) -> ControlState {
    let hw = hw_serial.trim();
    if !hw.is_empty()
        && let Some(st) = load_and_reconcile_gate_at(&control_gate_hw_file(hw))
        && (st.mode == "user" || st.mode == "handoff")
    {
        return st;
    }
    if !serial.is_empty()
        && let Some(st) = load_and_reconcile_gate_at(&control_gate_file(serial))
        && (st.mode == "user" || st.mode == "handoff")
    {
        return st;
    }
    ControlState::default_agent()
}

fn load_and_reconcile_persisted_gate(serial: &str) -> ControlState {
    if let Some(st) = load_and_reconcile_gate_at(&control_gate_file(serial))
        && (st.mode == "user" || st.mode == "handoff")
    {
        return st;
    }
    if any_hw_gate_or_discovery_exists()
        && let Some(hw) = resolve_hw_serial_for_gate(serial)
        && let Some(st) = load_and_reconcile_gate_at(&control_gate_hw_file(&hw))
        && (st.mode == "user" || st.mode == "handoff")
    {
        return st;
    }
    ControlState::default_agent()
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

/// Returns the authoritative live/persisted control state for `serial` (resolving USB↔Wi-Fi
/// physical `hw_serial` aliases cleanly, `X-P0-04`).
pub fn get_live_control_state(serial: &str) -> ControlState {
    let hw_opt = if any_hw_gate_or_discovery_exists() {
        resolve_hw_serial_for_gate(serial)
    } else {
        None
    };
    let persisted = load_and_reconcile_persisted_gate_for(serial, hw_opt.as_deref().unwrap_or(""));
    if let Some(rec) = find_discovery_for_device(serial, hw_opt.as_deref())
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

/// Checks if human takeover (`user`) or `handoff` is active (via persisted physical `hw_serial`
/// gate, serial gate, or live hub across USB↔Wi-Fi aliases, `X-P0-04`).
/// Fails CLOSED if an alive Live Deck hub for this physical phone cannot be reached.
pub fn enforce_live_control_gate(serial: &str) -> Result<(), String> {
    if let Some(st) = load_and_reconcile_gate_at(&control_gate_file(serial))
        && (st.mode == "user" || st.mode == "handoff")
    {
        return Err(format_control_lockout_error(serial, &st, "host gate"));
    }

    // Fast sub-0.05ms headless short-circuit when zero `gate_hw_*.json` and zero `live_*.port` exist
    if !any_hw_gate_or_discovery_exists() {
        return Ok(());
    }

    let hw_opt = resolve_hw_serial_for_gate(serial);
    if let Some(ref hw) = hw_opt
        && let Some(st) = load_and_reconcile_gate_at(&control_gate_hw_file(hw))
        && (st.mode == "user" || st.mode == "handoff")
    {
        return Err(format_control_lockout_error(serial, &st, "host gate"));
    }

    let Some(rec) = find_discovery_for_device(serial, hw_opt.as_deref()) else {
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
                remove_discovery_if_owned(&rec.serial, &rec.instance_id);
                return Ok(());
            }
            Err(format!(
                "[DROID_USER_IN_CONTROL] Live Deck for '{}' (pid {}, port {}) is unreachable ({}); failing closed to protect human control. Click 'Resume', run `droiddom -s {} resume`, or `droiddom -s {} mode headless`.",
                serial, rec.pid, rec.port, err, serial, serial
            ))
        }
    }
}

/// Emits real-time cursor/laser/action telemetry to `droiddom live` if active (also across USB↔Wi-Fi
/// aliases; `<0.05ms` short-circuit when no deck discovery file exists).
pub fn emit_live_telemetry(serial: &str, event: Value) {
    let rec = match read_discovery_record(serial) {
        Some(r) => r,
        None => {
            if !any_hw_gate_or_discovery_exists() {
                return;
            }
            let hw = resolve_hw_serial_for_gate(serial);
            let Some(r) = find_discovery_for_device(serial, hw.as_deref()) else {
                return;
            };
            r
        }
    };
    let body = event.to_string();
    let _ = tiny_http_post_auth(rec.port, "/api/telemetry", Some(&rec.token), &body, 60);
}

/// Explicitly sets control state (`agent` | `user` | `handoff`) from CLI or MCP (works in Headless & Visual!).
/// Always sends `expectedSerial` (`X-P0-03`) and persists by physical `hw_serial` fail-closed (`X-P0-04`/`X-BUG-P1-15`).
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

    let hw_serial = resolve_hw_serial_for_gate(&serial).unwrap_or_default();
    let since = if mode == "agent" { 0 } else { now_epoch_ms() };
    let persisted_state = ControlState {
        mode: mode.to_string(),
        reason: reason.to_string(),
        since_epoch_ms: since,
        owner_pid: 0,
    };
    persist_control_gate_state(&serial, &hw_serial, &persisted_state)?;

    if mode == "agent" {
        crate::adb_ops::cancel_android_handoff_notification(&serial);
    }

    let body = json!({
        "mode": mode,
        "reason": reason,
        "expectedSerial": serial
    })
    .to_string();

    let rec_opt = find_discovery_for_device(
        &serial,
        (!hw_serial.is_empty()).then_some(hw_serial.as_str()),
    );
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
                        obj.insert("delivered_via".into(), json!(["none"]));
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

    // 1. Reuse already-running hub strictly verified for THIS device (or its physical hw_serial alias)
    let hw_opt = if any_hw_gate_or_discovery_exists() {
        resolve_hw_serial_for_gate(&serial)
    } else {
        None
    };
    if let Some(existing) = find_discovery_for_device(&serial, hw_opt.as_deref())
        && let Ok(gate_val) = probe_hub_control_gate(&existing, 120)
        && (ui_port == 0 || existing.port == ui_port)
    {
        if open_window
            && force_reopen
            && !focus_existing_live_deck(&existing)
            && let Some(boot_url) = request_boot_url_from(&existing)
        {
            // X-P0-06: check the real bool outcome of focus_existing_live_deck; when false (browser
            // fallback / --no-open), mint a fresh one-time `/?boot=` URL and launch a browser window!
            let is_landscape = {
                let w = gate_val.get("physW").and_then(|n| n.as_u64()).unwrap_or(0);
                let h = gate_val.get("physH").and_then(|n| n.as_u64()).unwrap_or(0);
                w > h
            };
            if let Err(err) = launch_standalone_deck_window(&boot_url, is_landscape) {
                eprintln!("[DroidDOM] {}", err);
            }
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

#[derive(Debug, Clone, PartialEq)]
enum DeckStopOutcome {
    Stopped {
        port: u16,
        display_restored: Option<bool>,
        process_exited: bool,
    },
    HumanInControl {
        port: u16,
        mode: String,
        reason: String,
    },
    Failed {
        port: u16,
        error: String,
    },
}

/// Parses the JSON body of a tiny-HTTP error string (`"HTTP <code>: <body>"`).
fn parse_http_error_body(err: &str) -> Option<(u16, Value)> {
    let rest = err.strip_prefix("HTTP ")?;
    let (code_str, body) = rest.split_once(':')?;
    let code = code_str.trim().parse::<u16>().ok()?;
    let v = serde_json::from_str::<Value>(body.trim()).ok()?;
    Some((code, v))
}

/// Sends `/api/shutdown` and VERIFIES the outcome (`P1-27`): waits up to `SHUTDOWN_RPC_TIMEOUT_MS`
/// (beyond the deck's 2.5s display-restore budget), then confirms process exit. `caller_agent`
/// makes the hub refuse (`409 HUMAN_IN_CONTROL`) while a human `user`/`handoff` gate is active.
fn shutdown_discovery_record_as(rec: &LiveDiscoveryRecord, caller_agent: bool) -> DeckStopOutcome {
    let port = rec.port;
    let body = if caller_agent {
        r#"{"caller":"agent"}"#
    } else {
        "{}"
    };
    match tiny_http_post_auth(
        port,
        "/api/shutdown",
        Some(&rec.token),
        body,
        SHUTDOWN_RPC_TIMEOUT_MS,
    ) {
        Ok(resp) => {
            let v: Value = serde_json::from_str(&resp).unwrap_or_else(|_| json!({}));
            let display_restored = v.get("displayRestored").and_then(|b| b.as_bool());
            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut exited = rec.pid == 0 || !is_pid_alive(rec.pid);
            while !exited && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(40));
                exited = !is_pid_alive(rec.pid);
            }
            remove_discovery_if_owned(&rec.serial, &rec.instance_id);
            DeckStopOutcome::Stopped {
                port,
                display_restored,
                process_exited: exited,
            }
        }
        Err(e) => {
            if let Some((409, v)) = parse_http_error_body(&e)
                && v.get("code").and_then(|c| c.as_str()) == Some("HUMAN_IN_CONTROL")
            {
                return DeckStopOutcome::HumanInControl {
                    port,
                    mode: v
                        .get("mode")
                        .and_then(|m| m.as_str())
                        .unwrap_or("user")
                        .to_string(),
                    reason: v
                        .get("reason")
                        .and_then(|m| m.as_str())
                        .unwrap_or("")
                        .to_string(),
                };
            }
            if rec.pid > 0 && !is_pid_alive(rec.pid) {
                remove_discovery_if_owned(&rec.serial, &rec.instance_id);
                return DeckStopOutcome::Stopped {
                    port,
                    display_restored: None,
                    process_exited: true,
                };
            }
            DeckStopOutcome::Failed { port, error: e }
        }
    }
}

/// Gracefully shuts down any detached Visual Deck hub for `serial`, switching back to Headless mode.
/// Human/CLI-initiated: does not apply the agent human-control refusal. Returns `Err` when the
/// stop could not be verified OR when physical display restoration failed (`X-BUG-P1-16`).
pub fn stop_background_visual_deck(serial_opt: Option<&str>) -> Result<Option<u16>, String> {
    let serial = resolve_serial(serial_opt)?;
    validate_serial(&serial)?;
    let hw_opt = if any_hw_gate_or_discovery_exists() {
        resolve_hw_serial_for_gate(&serial)
    } else {
        None
    };
    let Some(rec) = find_discovery_for_device(&serial, hw_opt.as_deref()) else {
        return Ok(None);
    };
    match shutdown_discovery_record_as(&rec, false) {
        DeckStopOutcome::Stopped {
            port,
            display_restored: Some(false),
            ..
        } => Err(format!(
            "Live Deck for '{}' on port {} stopped, but physical display restoration failed (displayRestored=false). Press the phone power button or run `droiddom -s {} screen on`.",
            serial, port, serial
        )),
        DeckStopOutcome::Stopped { port, .. } => Ok(Some(port)),
        DeckStopOutcome::HumanInControl { port, .. } => Err(format!(
            "Live Deck for '{}' on port {} refused shutdown (human in control)",
            serial, port
        )),
        DeckStopOutcome::Failed { port, error } => Err(format!(
            "Failed stopping Live Deck for '{}' on port {} (pid {}): {}",
            serial, port, rec.pid, error
        )),
    }
}

/// Locates the deck to stop: by immutable `instance_id` across ALL discovery files first (USB <->
/// Wi-Fi migrated decks), else the deck currently registered for `serial` (or its physical `hw_serial`).
fn locate_deck_for_stop(
    serial: Option<&str>,
    expected_instance_id: Option<&str>,
) -> Option<LiveDiscoveryRecord> {
    if let Some(id) = expected_instance_id.filter(|s| !s.is_empty())
        && let Some(rec) = find_discovery_by_instance(id)
    {
        return Some(rec);
    }
    serial.and_then(|s| {
        let hw = if any_hw_gate_or_discovery_exists() {
            resolve_hw_serial_for_gate(s)
        } else {
            None
        };
        find_discovery_for_device(s, hw.as_deref())
    })
}

/// Gracefully shuts down a Visual Deck ONLY if the live hub's verified `instance_id` matches
/// `expected_instance_id` — prevents MCP EOF from killing an adopted CLI/user Live Deck
/// (`R2-P1-14`). Locates decks that migrated USB <-> Wi-Fi by `instance_id`, waits 4s for the
/// shutdown RPC, respects an active human takeover (`Err([DROID_USER_IN_CONTROL] ...)`), and
/// reports unconfirmed display restoration truthfully (`X-BUG-P1-16`).
pub fn stop_background_visual_deck_if_instance(
    serial: &str,
    expected_instance_id: &str,
) -> Result<Option<u16>, String> {
    validate_serial(serial)?;
    if expected_instance_id.is_empty() {
        return Ok(None);
    }
    let Some(rec) = locate_deck_for_stop(Some(serial), Some(expected_instance_id)) else {
        return Ok(None);
    };
    if !ct_eq(&rec.instance_id, expected_instance_id) {
        return Ok(None);
    }
    // Verify the live process itself reports matching instance_id before sending shutdown
    if let Ok(val) = probe_hub_control_gate(&rec, 250) {
        let live_id = val
            .get("instance_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !ct_eq(live_id, expected_instance_id) {
            return Ok(None);
        }
    }
    match shutdown_discovery_record_as(&rec, true) {
        DeckStopOutcome::Stopped {
            port,
            display_restored: Some(false),
            ..
        } => Err(format!(
            "Owned Live Deck for '{}' on port {} stopped, but physical display restoration failed (displayRestored=false). Run `droiddom -s {} screen on`.",
            rec.serial, port, rec.serial
        )),
        DeckStopOutcome::Stopped { port, .. } => Ok(Some(port)),
        DeckStopOutcome::HumanInControl { mode, reason, .. } => {
            let st = ControlState {
                mode,
                reason,
                since_epoch_ms: 0,
                owner_pid: rec.pid,
            };
            Err(format_control_lockout_error(&rec.serial, &st, "Live Deck"))
        }
        DeckStopOutcome::Failed { port, error } => Err(format!(
            "Failed stopping owned Live Deck on port {} (pid {}): {}",
            port, rec.pid, error
        )),
    }
}

/// Agent-initiated deck stop (e.g. `android_set_mode(headless)`): sends `{"caller":"agent"}` so the
/// hub refuses while a human `user`/`handoff` gate is active (`P0-07`), locates owned decks by
/// `expected_instance_id` across USB <-> Wi-Fi migrations, and verifies the stop (`P1-27`).
/// Returns `{ "status": "stopped" | "absent", "port", "displayRestored", ... }`.
pub fn stop_background_visual_deck_for_agent(
    serial_opt: Option<&str>,
    expected_instance_id: Option<&str>,
) -> Result<Value, String> {
    let serial = match serial_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            validate_serial(s)?;
            Some(s.to_string())
        }
        None if expected_instance_id.is_some_and(|s| !s.is_empty()) => None,
        None => Some(resolve_serial(None)?),
    };
    let Some(rec) = locate_deck_for_stop(serial.as_deref(), expected_instance_id) else {
        return Ok(json!({
            "status": "absent",
            "serial": serial,
            "port": Value::Null,
            "displayRestored": Value::Null
        }));
    };
    // Fail closed on a persisted human gate even before contacting the hub
    let persisted = load_and_reconcile_persisted_gate(&rec.serial);
    if persisted.mode == "user" || persisted.mode == "handoff" {
        return Err(format_control_lockout_error(
            &rec.serial,
            &persisted,
            "host gate",
        ));
    }
    match shutdown_discovery_record_as(&rec, true) {
        DeckStopOutcome::Stopped {
            port,
            display_restored,
            process_exited,
        } => Ok(json!({
            "status": "stopped",
            "serial": rec.serial,
            "instanceId": rec.instance_id,
            "port": port,
            "displayRestored": display_restored,
            "processExited": process_exited
        })),
        DeckStopOutcome::HumanInControl { mode, reason, .. } => {
            let st = ControlState {
                mode,
                reason,
                since_epoch_ms: 0,
                owner_pid: rec.pid,
            };
            Err(format_control_lockout_error(&rec.serial, &st, "Live Deck"))
        }
        DeckStopOutcome::Failed { port, error } => Err(format!(
            "Failed stopping Live Deck for '{}' on port {} (pid {}): {}",
            rec.serial, port, rec.pid, error
        )),
    }
}

/// Read-only check returning the active Live Deck port for `serial_opt` with ZERO boot-nonce
/// consumption (`X-BUG-P1-18`; used by `doctor`, `bench`, and status checks).
pub fn is_visual_deck_active(serial_opt: Option<&str>) -> Option<u16> {
    let serial = match serial_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => resolve_serial(None).ok()?,
    };
    let hw_opt = if any_hw_gate_or_discovery_exists() {
        resolve_hw_serial_for_gate(&serial)
    } else {
        None
    };
    let rec = find_discovery_for_device(&serial, hw_opt.as_deref())?;
    if probe_hub_control_gate(&rec, 120).is_ok() {
        Some(rec.port)
    } else {
        None
    }
}

/// Returns a ONE-TIME bootstrap URL (`/?boot=<nonce>`) for the running deck of `serial`, minted
/// via its token-authenticated API. Never falls back to a bare `403` origin URL (`X-P0-06`).
pub fn query_visual_deck_url(serial: &str) -> Option<String> {
    let hw_opt = if any_hw_gate_or_discovery_exists() {
        resolve_hw_serial_for_gate(serial)
    } else {
        None
    };
    let rec = find_discovery_for_device(serial, hw_opt.as_deref())?;
    if probe_hub_control_gate(&rec, 100).is_ok() {
        request_boot_url_from(&rec)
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

    // 1. Resolve serial & best-effort hw_serial BEFORE connecting or binding a new hub.
    // X-P2-01: when no explicit `--serial` was forced and 0 devices are attached, enter
    // `waiting_for_device` so users can plug in USB or pair Wi-Fi ADB right from the GUI!
    let initial_serial_opt = match resolve_serial_detailed(serial_opt) {
        Ok(s) => {
            validate_serial(&s)?;
            Some(s)
        }
        Err(e) if serial_opt.is_none() && e.code == "NO_ONLINE_DEVICE" => None,
        Err(e) => return Err(e.message),
    };

    let handle_existing_owner = |existing: &LiveDiscoveryRecord| {
        if auto_open_window {
            // X-P0-06: verify real focus outcome; when false (browser fallback / --no-open),
            // mint a fresh 2-minute `/?boot=<nonce>` and launch the browser window!
            if focus_existing_live_deck(existing) {
                println!(
                    "DroidDOM Live Deck is already running for {} (port {}) — focused native overlay window.",
                    existing.serial, existing.port
                );
            } else if let Some(boot_url) = request_boot_url_from(existing) {
                let is_landscape = probe_hub_control_gate(existing, 250)
                    .ok()
                    .map(|v| {
                        let w = v.get("physW").and_then(|n| n.as_u64()).unwrap_or(0);
                        let h = v.get("physH").and_then(|n| n.as_u64()).unwrap_or(0);
                        w > h
                    })
                    .unwrap_or(false);
                match launch_standalone_deck_window(&boot_url, is_landscape) {
                    Ok(()) => {
                        println!(
                            "DroidDOM Live Deck is already running for {} (port {}) — opened browser window.",
                            existing.serial, existing.port
                        );
                    }
                    Err(err) => {
                        eprintln!("[DroidDOM] {}", err);
                        println!(
                            "DroidDOM Live Deck is already running for {} (port {}), but automatic browser launch failed. Open this one-time URL within 2 minutes:\n  {}",
                            existing.serial, existing.port, boot_url
                        );
                    }
                }
            } else {
                println!(
                    "DroidDOM Live Deck is already running for {} (port {}), but could not focus or mint a launch link. Run `droiddom -s {} stop` and restart `droiddom live`.",
                    existing.serial, existing.port, existing.serial
                );
            }
        } else {
            println!(
                "DroidDOM Live Deck is already running for {} (port {}; run `droiddom -s {} live` to open or focus a window).",
                existing.serial, existing.port, existing.serial
            );
        }
    };

    let token = generate_random_hex_128();
    let instance_id = generate_random_hex_128();
    let initial_prefs = load_user_prefs();

    let (
        serial,
        hw_serial,
        model,
        rom,
        android_version,
        init_conn_state,
        init_screen_off,
        init_interactive,
        init_rot_frozen,
        init_w,
        init_h,
        init_rot,
        video_fwd_port,
        deck_lock,
        initial_control,
    ) = if let Some(serial) = initial_serial_opt {
        let mut hw_serial = String::new();
        let mut pre_android_version = String::new();
        if let Ok(devs) = list_adb_devices_detailed(true)
            && let Some(cur) = devs.iter().find(|d| d.serial == serial)
        {
            hw_serial = cur.hw_serial.clone();
            pre_android_version = cur.android_version.clone();
        }

        // Single-owner guard: reuse/focus an existing healthy Live Deck instead of launching a competing twin
        if let Some(existing) = find_other_live_deck_owner(&serial, &hw_serial, "") {
            handle_existing_owner(&existing);
            return Ok(());
        }

        // Acquire the kernel-held physical-identity lease (hw_serial + serial) BEFORE spawning the
        // daemon, changing display power, or starting streams (`P1-10`/`P1-11`).
        let deck_lock = match DeckLockGuard::acquire_for_device(&serial, &hw_serial, &instance_id) {
            Ok(guard) => guard,
            Err(DeckLockAcquireError::Contended { holder }) => {
                // The holder may still be initializing; give it a moment to publish discovery
                let wait_deadline = Instant::now() + Duration::from_millis(3000);
                loop {
                    if let Some(existing) =
                        find_other_live_deck_owner(&serial, &hw_serial, &instance_id)
                    {
                        handle_existing_owner(&existing);
                        return Ok(());
                    }
                    match DeckLockGuard::acquire_for_device(&serial, &hw_serial, &instance_id) {
                        Ok(guard) => break guard,
                        Err(DeckLockAcquireError::Io(e)) => return Err(e),
                        Err(DeckLockAcquireError::Contended { .. }) => {}
                    }
                    if Instant::now() >= wait_deadline {
                        let pid_note = deck_lock_contended_owner_pid(&holder)
                            .map(|p| format!("pid {}", p))
                            .unwrap_or_else(|| holder.clone());
                        return Err(format!(
                            "Another DroidDOM Live Deck ({}) already owns device '{}'",
                            pid_note, serial
                        ));
                    }
                    thread::sleep(Duration::from_millis(80));
                }
            }
            Err(DeckLockAcquireError::Io(e)) => return Err(e),
        };

        // Re-check cross-transport (USB <-> Wi-Fi) ownership after acquiring our per-serial lockfile
        if let Some(existing) = find_other_live_deck_owner(&serial, &hw_serial, &instance_id) {
            drop(deck_lock);
            handle_existing_owner(&existing);
            return Ok(());
        }

        let mut boot_client = DaemonClient::connect_or_spawn(Some(&serial), privilege)?;
        if auto_wake {
            let _ = boot_client.request("wake");
        }

        let _ = boot_client.request(&format!(
            "stream_config\t{}\t{}\t{}",
            initial_prefs.max_edge, initial_prefs.bitrate, initial_prefs.fps
        ));

        let info_raw = boot_client.request("info")?;
        let video_fwd_port = ensure_video_forward_port(&serial)?;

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
        if android_version.is_empty() {
            android_version = pre_android_version;
        }
        let init_screen_off = info_v
            .get("screenPowerOff")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let init_interactive = info_v
            .get("interactive")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let init_rot_frozen = info_v
            .get("rotationFrozen")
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

        if hw_serial.is_empty()
            && let Ok(devs) = list_adb_devices_detailed(true)
            && let Some(cur) = devs.iter().find(|d| d.serial == serial)
        {
            hw_serial = cur.hw_serial.clone();
            if android_version.is_empty() {
                android_version = cur.android_version.clone();
            }
        }

        let mut initial_control = load_and_reconcile_persisted_gate_for(&serial, &hw_serial);
        if initial_control.mode == "user" {
            initial_control.owner_pid = std::process::id();
            let _ = persist_control_gate_state(&serial, &hw_serial, &initial_control);
        }

        (
            serial,
            hw_serial,
            model,
            rom,
            android_version,
            "connected".to_string(),
            init_screen_off,
            init_interactive,
            init_rot_frozen,
            init_w,
            init_h,
            init_rot,
            video_fwd_port,
            Some(deck_lock),
            initial_control,
        )
    } else {
        (
            String::new(),
            String::new(),
            "No device connected".to_string(),
            "-".to_string(),
            String::new(),
            "waiting_for_device".to_string(),
            false,
            true,
            false,
            1080u32,
            2400u32,
            0i32,
            0u16,
            None,
            ControlState::default_agent(),
        )
    };

    let bind_addr = format!("127.0.0.1:{}", ui_port);
    let listener = TcpListener::bind(&bind_addr)
        .map_err(|e| format!("Failed binding Live Deck on {}: {}", bind_addr, e))?;
    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("Failed reading bound address: {}", e))?
        .port();

    let marker_file = if !serial.is_empty() {
        let discovery = LiveDiscoveryRecord {
            port: actual_port,
            serial: serial.clone(),
            hw_serial: hw_serial.clone(),
            pid: std::process::id(),
            instance_id: instance_id.clone(),
            token: token.clone(),
        };
        write_discovery_record(&discovery)?;
        live_port_discovery_file(&serial)
    } else {
        PathBuf::new()
    };

    let effective_parent_pid = parent_pid
        .or_else(|| {
            env::var("DROIDDOM_PARENT_PID")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
        })
        .filter(|&p| p > 0);

    println!("DroidDOM v{} Live Overlay", env!("CARGO_PKG_VERSION"));
    if !serial.is_empty() {
        println!("  Device  : {} ({} · {})", serial, model, rom);
        println!(
            "  Stream  : {}fps H.264 (127.0.0.1:{} -> device:27919)",
            initial_prefs.fps, video_fwd_port
        );
    } else {
        println!(
            "  Device  : Waiting for device (plug in USB or pair Wi-Fi ADB in Devices & Wi-Fi)"
        );
    }
    // Never print a clickable bare origin URL (returns 403 without session cookie, `X-P0-06`)
    if auto_open_window {
        println!(
            "  Overlay : 127.0.0.1:{} (local session-cookie auth)",
            actual_port
        );
    } else {
        println!(
            "  Overlay : 127.0.0.1:{} (local session-cookie auth; run `droiddom live` to open window)",
            actual_port
        );
    }

    let initial_pinned = initial_prefs.pinned;
    let overlay_proxy = Arc::new(Mutex::new(None));
    let hub = Arc::new(LiveHub {
        session: (
            Mutex::new(SessionState {
                ident: ActiveSessionIdentity {
                    serial: serial.clone(),
                    hw_serial,
                    epoch: 1,
                    transitioning: false,
                },
                in_flight: 0,
            }),
            Condvar::new(),
        ),
        active_model: RwLock::new(model.clone()),
        active_rom: RwLock::new(rom),
        active_android_version: RwLock::new(android_version),
        conn_state: RwLock::new(init_conn_state),
        screen_power_off: AtomicBool::new(init_screen_off),
        device_interactive: AtomicBool::new(init_interactive),
        rotation_frozen: AtomicBool::new(init_rot_frozen),
        conflict_reason: Mutex::new(None),
        active_touch_pointer: Mutex::new(None),
        logs: Mutex::new(VecDeque::with_capacity(MAX_HUB_LOGS)),
        prefs: Mutex::new(initial_prefs),
        device_switch_lock: Mutex::new(()),
        cleanup_state: (Mutex::new(CleanupPhase::Running), Condvar::new()),
        display_restored_on_shutdown: AtomicBool::new(true),
        deck_lock: Mutex::new(deck_lock),
        stream_health: Mutex::new(RapidEofTracker::new()),
        caches_invalidated_serial: Mutex::new(None),
        privilege,
        port: actual_port,
        auto_open_window,
        had_viewer: AtomicBool::new(false),
        viewer_grace_gen: AtomicU64::new(0),
        instance_id,
        token,
        boot_nonces: Mutex::new(HashMap::new()),
        deck_sessions: Mutex::new(VecDeque::new()),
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
        viewer_renderers: Mutex::new(HashMap::new()),
        overlay_proxy: Arc::clone(&overlay_proxy),
    });

    if !serial.is_empty() {
        hub.push_log(
            "info",
            format!(
                "Live Deck connected to {} ({} · {})",
                serial,
                model,
                infer_transport(&serial)
            ),
        );
    } else {
        hub.push_log(
            "info",
            "Live Deck started with 0 devices — plug in USB or pair Wi-Fi ADB in Devices & Wi-Fi.",
        );
    }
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
            let (updated, save_error) = match update_and_persist_prefs(&json!({ "pinned": pinned }))
            {
                Ok(merged) => {
                    *pin_hub.prefs.lock().unwrap() = merged.clone();
                    (merged, None)
                }
                Err(e) => {
                    let mut p = pin_hub.prefs.lock().unwrap();
                    p.pinned = pinned;
                    (p.clone(), Some(e))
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
                    "wifiPort": updated.wifi_port,
                    "saveError": save_error
                })
                .to_string(),
            );
        });
        let zoom_hub = Arc::clone(&hub);
        let on_zoom_change: Box<dyn Fn(crate::overlay_win::ZoomTelemetry) + Send> =
            Box::new(move |z| {
                zoom_hub.broadcast_text(
                    &json!({
                        "type": "zoom_update",
                        "requestedZoom": z.requested_zoom,
                        "effectiveZoom": z.effective_zoom,
                        "fitExpanded": z.fit_expanded,
                        "clampedByMonitor": z.clamped_by_monitor
                    })
                    .to_string(),
                );
            });
        let close_hub = Arc::clone(&hub);
        let on_close: Box<dyn FnOnce(bool) + Send> = Box::new(move |user_initiated| {
            close_hub.graceful_shutdown(user_initiated);
        });
        // Each WebView build attempt gets its own fresh single-use bootstrap URL (`P0-03`)
        let url_hub = Arc::clone(&hub);
        let url_provider: Box<dyn Fn() -> String + Send> =
            Box::new(move || url_hub.mint_boot_url());
        if let Err(err) = crate::overlay_win::run_transparent_overlay(
            url_provider,
            (init_w.max(1), init_h.max(1), init_rot),
            initial_pinned,
            overlay_proxy,
            marker_file,
            crate::overlay_win::OverlayCallbacks {
                on_pin_change: Some(on_pin_change),
                on_zoom_change: Some(on_zoom_change),
                on_close: Some(on_close),
            },
        ) {
            eprintln!(
                "[DroidDOM] Transparent native overlay unavailable ({}), falling back to standalone app window.",
                err
            );
            hub.push_log(
                "warn",
                format!(
                    "Native overlay unavailable, using browser fallback: {}",
                    err
                ),
            );
            if let Err(launch_err) =
                launch_standalone_deck_window(&hub.mint_boot_url(), init_w > init_h)
            {
                eprintln!("[DroidDOM] {}", launch_err);
                hub.push_log("error", launch_err);
            }
            let _ = accept_handle.join();
        }
    } else {
        let _ = accept_handle.join();
    }

    hub.graceful_shutdown(false);
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
fn windows_app_browser_candidates(local_app_data: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
    ];
    if let Some(local) = local_app_data
        && !local.is_empty()
    {
        paths.push(
            PathBuf::from(local)
                .join("Google")
                .join("Chrome")
                .join("Application")
                .join("chrome.exe"),
        );
    }
    paths
}

/// Opens the deck in a standalone browser/app window (fallback when the native overlay is
/// unavailable). Propagates launcher failures with the one-time URL to open manually and the GUI
/// prerequisites (`P1-07`) instead of silently discarding them.
fn launch_standalone_deck_window(url: &str, is_landscape: bool) -> Result<(), String> {
    let hint = |detail: String| -> String {
        let prereq = if cfg!(target_os = "windows") {
            "Install Microsoft Edge/Chrome or the WebView2 Runtime (`winget install Microsoft.EdgeWebView2Runtime`)."
        } else if cfg!(target_os = "macos") {
            "Ensure a desktop session and a default browser (Chrome/Edge/Safari 16.4+ with WebCodecs)."
        } else {
            "Run inside an X11/Wayland desktop session with `xdg-open` and a Chromium-based browser (WebCodecs), or install webkit2gtk-4.1 for the native overlay."
        };
        format!(
            "Failed to open Live Deck window ({}). Open this one-time URL manually within 2 minutes: {} — {}",
            detail, url, prereq
        )
    };
    #[cfg(target_os = "windows")]
    {
        let app_arg = format!("--app={}", url);
        let win_size = if is_landscape {
            "--window-size=920,560"
        } else {
            // X-UX-P1-03: widen portrait browser fallback so side drawer doesn't drop into <520px sheet
            "--window-size=760,860"
        };
        let mut last_err = String::from("no Edge/Chrome installation found");
        for p in windows_app_browser_candidates(env::var_os("LOCALAPPDATA").as_deref()) {
            if p.exists() {
                let mut cmd = Command::new(&p);
                cmd.args([&app_arg, win_size]);
                crate::adb_ops::apply_no_window(&mut cmd);
                match cmd.spawn() {
                    Ok(_) => return Ok(()),
                    Err(e) => last_err = format!("{}: {}", p.display(), e),
                }
            }
        }
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        crate::adb_ops::apply_no_window(&mut cmd);
        match cmd.spawn().and_then(|mut c| c.wait()) {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(hint(format!(
                "{}; `start` exited with {}",
                last_err, status
            ))),
            Err(e) => Err(hint(format!("{}; `start` failed: {}", last_err, e))),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = is_landscape;
        match Command::new("open").arg(url).status() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(hint(format!("`open` exited with {}", s))),
            Err(e) => Err(hint(format!("`open` failed: {}", e))),
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = is_landscape;
        if env::var_os("DISPLAY").is_none() && env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err(hint("no DISPLAY or WAYLAND_DISPLAY in environment".into()));
        }
        match Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(hint(format!("`xdg-open` exited with {}", s))),
            Err(e) => Err(hint(format!("`xdg-open` failed: {}", e))),
        }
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

const DECK_FORBIDDEN_HTML: &[u8] = b"<!doctype html><html><head><meta charset=\"utf-8\"><title>DroidDOM Live Deck</title></head><body style=\"font-family:system-ui;background:#111;color:#ddd;padding:24px\"><h1>403 Forbidden</h1><p>This Live Deck only opens through its one-time launch link. Run <code>droiddom live</code> (or <code>droiddom mode visual</code>) to open or focus the window.</p></body></html>";

/// Extracts one cookie value from a `Cookie:` header.
fn extract_cookie(cookie_header: Option<&str>, name: &str) -> Option<String> {
    cookie_header?.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k.trim() == name).then(|| v.trim().to_string())
    })
}

fn is_hex_token_128(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Pure single-use nonce redemption with LRU eviction and session reuse (`X-P2-18`):
/// an unknown, malformed, already-used or expired nonce yields `None`; a valid one is consumed
/// and reuses `existing_sid` if already valid (bumping it to MRU) or mints a fresh session id
/// evicting the least-recently-used entry when at capacity.
fn redeem_boot_nonce_in(
    nonces: &mut HashMap<String, Instant>,
    sessions: &mut VecDeque<String>,
    nonce: &str,
    existing_sid: Option<&str>,
    now: Instant,
) -> Option<String> {
    let nonce = nonce.trim();
    if !is_hex_token_128(nonce) {
        return None;
    }
    let key = nonces.keys().find(|k| ct_eq(k, nonce)).cloned()?;
    let expiry = nonces.remove(&key)?;
    if expiry <= now {
        return None;
    }
    if let Some(cur) = existing_sid
        && is_hex_token_128(cur)
        && let Some(pos) = sessions.iter().position(|known| ct_eq(known, cur))
        && let Some(reused) = sessions.remove(pos)
    {
        sessions.push_back(reused.clone());
        return Some(reused);
    }
    while sessions.len() >= MAX_DECK_SESSIONS {
        sessions.pop_front();
    }
    let sid = generate_random_hex_128();
    sessions.push_back(sid.clone());
    Some(sid)
}

/// `GET /` gate (`P0-03` / `X-BUG-P1-06`): a valid one-time `?boot=<nonce>` is exchanged for a
/// port-scoped `droiddom_sid_<port>` `HttpOnly; SameSite=Strict; Path=/` session cookie
/// (303 -> `/`, so the nonce leaves the address bar); reloads authenticate with the cookie.
/// Anything else gets `403` with ZERO token exposure.
fn serve_deck_bootstrap(
    stream: &mut TcpStream,
    hub: &LiveHub,
    head: &ParsedHttpHead,
) -> Result<(), String> {
    let cookie_name = session_cookie_name(hub.port);
    let existing_sid = extract_cookie(head.cookie.as_deref(), &cookie_name);
    if let Some(nonce) = extract_query_param(&head.raw_path, "boot")
        && let Some(sid) = hub.redeem_boot_nonce(&nonce, existing_sid.as_deref())
    {
        let cookie = format!("{}={}; HttpOnly; SameSite=Strict; Path=/", cookie_name, sid);
        return write_http_response_with_headers(
            stream,
            303,
            "text/plain; charset=utf-8",
            b"See Other",
            &[("Set-Cookie", cookie.as_str()), ("Location", "/")],
        );
    }
    let authed = existing_sid
        .as_deref()
        .is_some_and(|sid| is_hex_token_128(sid) && hub.is_valid_deck_session(sid));
    if !authed {
        return write_http_response(stream, 403, "text/html; charset=utf-8", DECK_FORBIDDEN_HTML);
    }
    let serial = hub.active_serial();
    let model = hub.active_model();
    let html = inject_deck_bootstrap(LIVE_DECK_HTML, &hub.token, &serial, &model);
    write_http_response(stream, 200, "text/html; charset=utf-8", html.as_bytes())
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
    cookie: Option<String>,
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
    let mut cookie: Option<String> = None;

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
                cookie,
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
                "cookie" => cookie = Some(val_trim.to_string()),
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

    if head.method == "GET" && (head.path == "/" || head.path == "/index.html") {
        return serve_deck_bootstrap(&mut stream, &hub, &head);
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

    let max_body = if head.method == "POST" && head.path == "/api/file/upload" {
        MAX_FILE_UPLOAD_BODY_BYTES
    } else {
        MAX_HTTP_BODY_BYTES
    };
    if head.content_len > max_body {
        let msg = if max_body == MAX_FILE_UPLOAD_BODY_BYTES {
            br#"{"ok":false,"error":"Upload request exceeds 36 MiB limit (max 25 MiB file)"}"#
                .as_slice()
        } else {
            br#"{"ok":false,"error":"Request body exceeds 1 MiB limit"}"#.as_slice()
        };
        return write_http_response(&mut stream, 413, "application/json", msg);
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

    if head.method == "POST" && head.path == "/api/file/upload" {
        // Large authenticated uploads & `adb push` need a longer I/O deadline than control RPCs
        let _ = reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(30_000)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(30_000)));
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

    let is_ui_caller = head.origin.is_some();
    match dispatch_http_route(
        &head.method,
        &head.path,
        &head.raw_path,
        &body_str,
        is_ui_caller,
        &hub,
        &mut stream,
    ) {
        Ok(()) => Ok(()),
        Err((status, msg)) => {
            let err_json = json!({ "ok": false, "error": msg }).to_string();
            write_http_response(&mut stream, status, "application/json", err_json.as_bytes())
        }
    }
}

/// Validates `sessionEpoch` (+ optional `expectedSerial`) and returns a non-blocking RAII
/// `SessionLease` across device dispatch, or writes `400 MISSING_SESSION_EPOCH` /
/// `409 STALE_SESSION` and returns `None` (`P0-01` / `X-BUG-P1-07`).
fn lease_session_or_respond<'a>(
    stream: &mut TcpStream,
    hub: &'a LiveHub,
    req_epoch: Option<&Value>,
    expected_serial: Option<&str>,
) -> Result<Option<SessionLease<'a>>, (u16, String)> {
    match hub.acquire_session_lease(req_epoch, expected_serial) {
        Ok(lease) => Ok(Some(lease)),
        Err(err) => {
            let (status, body) = err.status_and_body();
            write_http_response(
                stream,
                status,
                "application/json",
                body.to_string().as_bytes(),
            )
            .map_err(|e| (500, e))?;
            Ok(None)
        }
    }
}

fn lease_from_body<'a>(
    stream: &mut TcpStream,
    hub: &'a LiveHub,
    v: &Value,
) -> Result<Option<SessionLease<'a>>, (u16, String)> {
    lease_session_or_respond(
        stream,
        hub,
        v.get("sessionEpoch"),
        v.get("expectedSerial").and_then(|s| s.as_str()),
    )
}

fn lease_from_query<'a>(
    stream: &mut TcpStream,
    hub: &'a LiveHub,
    raw_path: &str,
) -> Result<Option<SessionLease<'a>>, (u16, String)> {
    let epoch = query_session_epoch_value(raw_path);
    let expected = extract_query_param(raw_path, "expectedSerial");
    lease_session_or_respond(stream, hub, epoch.as_ref(), expected.as_deref())
}

/// MIME -> canonical file extension for pasted/dropped uploads (`P1-38`).
fn extension_for_mime(mime: &str) -> Option<&'static str> {
    let main = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    Some(match main.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" | "image/pjpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" | "image/x-ms-bmp" => "bmp",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/avif" => "avif",
        "image/svg+xml" => "svg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/vnd.android.package-archive" => "apk",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/csv" => "csv",
        _ => return None,
    })
}

fn is_media_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "bmp"
            | "heic"
            | "heif"
            | "avif"
            | "mp4"
            | "webm"
            | "mov"
            | "mp3"
            | "ogg"
            | "wav"
    )
}

/// Applies the MIME-derived extension to a sanitized upload name: appends it when the name has
/// no extension (or the `.bin` placeholder) and replaces an extension that contradicts an image
/// MIME type (e.g. `photo.bin` + `image/jpeg` -> `photo.jpg`).
fn apply_mime_extension(sanitized_name: &str, mime: Option<&str>) -> String {
    let Some(ext) = mime.and_then(extension_for_mime) else {
        return sanitized_name.to_string();
    };
    let (stem, cur_ext) = match sanitized_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e.to_ascii_lowercase())),
        _ => (sanitized_name, None),
    };
    let equivalent = |a: &str, b: &str| {
        a == b || matches!((a, b), ("jpg", "jpeg") | ("jpeg", "jpg") | ("heic", "heif"))
    };
    match cur_ext.as_deref() {
        None | Some("bin") => format!("{}.{}", stem, ext),
        Some(cur) if equivalent(cur, ext) => sanitized_name.to_string(),
        Some(cur) if ext_is_image(ext) && (!is_media_extension(cur) || ext_is_image(cur)) => {
            format!("{}.{}", stem, ext)
        }
        _ => sanitized_name.to_string(),
    }
}

fn ext_is_image(ext: &str) -> bool {
    is_image_filename(&format!("x.{}", ext))
}

/// Returns `name`, or `stem_1.ext`, `stem_2.ext`, ... — the first candidate not in `existing`.
fn dedupe_upload_name(name: &str, existing: &HashSet<String>) -> String {
    if !existing.contains(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (name, None),
    };
    for i in 1..10_000u32 {
        let cand = match ext {
            Some(e) => format!("{}_{}.{}", stem, i, e),
            None => format!("{}_{}", stem, i),
        };
        if !existing.contains(&cand) {
            return cand;
        }
    }
    format!("{}_{}", generate_random_hex_128(), name)
}

/// Lists existing file names in an on-device directory for upload deduplication (`X-BUG-P1-02`).
/// Propagates ADB/shell errors instead of swallowing them with `.unwrap_or_default()`.
fn list_remote_dir_names(serial: &str, remote_dir: &str) -> Result<HashSet<String>, String> {
    let out =
        crate::adb_ops::run_adb_timeout(&["-s", serial, "shell", "ls", "-1", remote_dir], 4000)
            .map_err(|e| format!("Failed listing remote directory {}: {}", remote_dir, e))?;
    if out.contains("Permission denied") || out.contains("Not a directory") {
        return Err(format!(
            "Failed listing remote directory {}: {}",
            remote_dir,
            out.trim()
        ));
    }
    Ok(out
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.contains("No such file"))
        .collect())
}

type UploadDirLockMap = Mutex<HashMap<(String, String), Arc<Mutex<()>>>>;

/// Serializes upload naming + atomic no-clobber remote rename per `(serial, remote_dir)` (`X-BUG-P1-02`).
fn upload_dir_mutex(serial: &str, remote_dir: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<UploadDirLockMap> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry((serial.to_string(), remote_dir.to_string()))
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

struct RemoteTempCleanupGuard {
    serial: String,
    remote_tmp_path: String,
    armed: bool,
}

impl RemoteTempCleanupGuard {
    fn new(serial: String, remote_tmp_path: String) -> Self {
        Self {
            serial,
            remote_tmp_path,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RemoteTempCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            let rm_cmd = format!("rm -f -- '{}'", self.remote_tmp_path);
            let _ = crate::adb_ops::run_adb_timeout(&["-s", &self.serial, "shell", &rm_cmd], 2500);
        }
    }
}

/// Extracts a `content://...` URI from `content call --method scan_file` output if present.
fn extract_content_uri(text: &str) -> Option<String> {
    let start = text.find("content://")?;
    let rest = &text[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '}' | ']' | ',' | ')' | '"' | '\''))
        .unwrap_or(rest.len());
    let uri = &rest[..end];
    if uri.len() > "content://".len() {
        Some(uri.to_string())
    } else {
        None
    }
}

/// Parses `content call --uri content://media --method scan_file` output (`X-BUG-P1-24`):
/// - `Some(Some(uri))` when a concrete `content://...` URI was returned.
/// - `Some(None)` when Android 13–17 printed a lazy Parcelable (`android.intent.extra.STREAM=Supplier{VAL_PARCELABLE@`),
///   which confirms MediaProvider indexed the file.
/// - `None` when scanning was not confirmed (e.g. `uri=null`, error, or legacy broadcast output).
fn parse_content_call_scan_output(text: &str) -> Option<Option<String>> {
    if let Some(uri) = extract_content_uri(text) {
        return Some(Some(uri));
    }
    if text.contains("android.intent.extra.STREAM=Supplier{VAL_PARCELABLE@") {
        return Some(None);
    }
    None
}

/// Triggers a single real Android 10+ media scan via micro-agent `scan_media\t<path>` (with
/// `content call --uri content://media --method scan_file` fallback) and returns the honest
/// `(media_scanned, media_scan_uri, media_scan_error)` tuple (`X-BUG-P1-24`).
fn scan_uploaded_media(
    serial: &str,
    privilege: PrivilegeMode,
    remote_path: &str,
) -> (bool, Option<String>, Option<String>) {
    if let Ok(mut client) = DaemonClient::connect_or_spawn(Some(serial), privilege)
        && let Ok(raw) = client.request_with_timeout(&format!("scan_media\t{}", remote_path), 4000)
        && let Ok(val) = check_agent_ok(&raw)
    {
        let scanned = val
            .get("scanned")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let uri = val
            .get("uri")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| s.starts_with("content://"))
            .map(String::from);
        let err = val
            .get("err")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if scanned {
            return (true, uri, None);
        }
        return (
            false,
            uri,
            Some(err.unwrap_or_else(|| "MediaStore scan did not confirm indexing".into())),
        );
    }

    // Fallback: Android 10+ MediaStore content call (never falsely claims success from result=0!)
    let call_cmd = format!(
        "content call --uri content://media --method scan_file --arg '{}' 2>&1",
        remote_path
    );
    match crate::adb_ops::run_adb_timeout(&["-s", serial, "shell", &call_cmd], 4000) {
        Ok(out) => {
            if let Some(uri_opt) = parse_content_call_scan_output(&out) {
                (true, uri_opt, None)
            } else {
                (
                    false,
                    None,
                    Some(format!(
                        "MediaStore scan not confirmed: {}",
                        out.trim().chars().take(160).collect::<String>()
                    )),
                )
            }
        }
        Err(e) => (false, None, Some(format!("MediaStore scan failed: {}", e))),
    }
}

/// Fast `<1ms` preemption signal to cancel any in-flight automated touch gesture on the phone (`X-BUG-P1-05`).
fn send_abort_input_fast(serial: &str, privilege: PrivilegeMode) {
    if serial.is_empty() {
        return;
    }
    if let Ok(mut client) = DaemonClient::connect_or_spawn(Some(serial), privilege) {
        let _ = client.request_with_timeout("abort_input", 200);
    }
}

/// Exclusive, randomly named private temp file for one upload (`P1-28`); removed on drop, which
/// the caller holds until `adb push` has finished reading it.
struct UploadTempFile {
    path: PathBuf,
}

impl UploadTempFile {
    fn create(bytes: &[u8]) -> Result<Self, String> {
        let dir = deck_state_dir().join("uploads");
        ensure_private_dir(&dir);
        for _ in 0..4 {
            let path = dir.join(format!("upload_{}.tmp", generate_random_hex_128()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    set_owner_only_permissions(&path);
                    let guard = Self { path };
                    f.write_all(bytes)
                        .and_then(|_| f.sync_all())
                        .map_err(|e| format!("Failed writing upload temp file: {}", e))?;
                    return Ok(guard);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Failed creating upload temp file: {}", e)),
            }
        }
        Err("Failed creating a unique upload temp file".into())
    }
}

impl Drop for UploadTempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn is_image_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn sanitize_upload_filename(raw: &str, now_ms: u64) -> String {
    let leaf = raw
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("")
        .trim();

    let (raw_stem, raw_ext) = match leaf.rsplit_once('.') {
        Some((s, e))
            if !e.is_empty() && e.len() <= 12 && e.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (s, Some(e))
        }
        _ => (leaf, None),
    };

    let clean_piece = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        let mut prev_us = false;
        for ch in s.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                out.push(ch);
                prev_us = ch == '_';
            } else if !prev_us {
                out.push('_');
                prev_us = true;
            }
        }
        while out.contains("..") {
            out = out.replace("..", "_");
        }
        out.trim_matches(['.', '_', '-']).to_string()
    };

    let mut stem = clean_piece(raw_stem);
    if stem.is_empty() || stem.bytes().all(|b| matches!(b, b'_' | b'.' | b'-')) {
        stem = format!("paste_{}", now_ms);
    }

    const MAX_STEM_LEN: usize = 96;
    if stem.len() > MAX_STEM_LEN {
        stem.truncate(MAX_STEM_LEN);
        stem = stem.trim_end_matches(['.', '_', '-']).to_string();
        if stem.is_empty() {
            stem = format!("paste_{}", now_ms);
        }
    }

    match raw_ext {
        Some(ext) => format!("{}.{}", stem, ext),
        None => {
            if leaf.is_empty() || clean_piece(leaf).is_empty() {
                format!("paste_{}.bin", now_ms)
            } else {
                stem
            }
        }
    }
}

fn resolve_upload_target_dir(
    target_dir: &str,
    sanitized_name: &str,
) -> Result<&'static str, String> {
    match target_dir.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => {
            if is_image_filename(sanitized_name) {
                Ok("/sdcard/Pictures/DroidDOM")
            } else {
                Ok("/sdcard/Download/DroidDOM")
            }
        }
        "pictures" => Ok("/sdcard/Pictures/DroidDOM"),
        "download" => Ok("/sdcard/Download/DroidDOM"),
        other => Err(format!(
            "Invalid targetDir '{}'; expected auto|download|pictures",
            other
        )),
    }
}

fn dispatch_http_route(
    method: &str,
    path: &str,
    raw_path: &str,
    body_str: &str,
    is_ui_caller: bool,
    hub: &Arc<LiveHub>,
    stream: &mut TcpStream,
) -> Result<(), (u16, String)> {
    match (method, path) {
        ("POST", "/api/boot-url") => {
            // Token-authenticated (same-user discovery file) mint of a one-time bootstrap URL
            let out = json!({ "ok": true, "url": hub.mint_boot_url() }).to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/open-in-browser") => {
            // X-UX-P1-01: mints a fresh 2-min one-time URL and (unless launch:false / open:false)
            // launches a standalone browser window!
            let v: Value = if body_str.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(body_str)
                    .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?
            };
            let should_launch = v.get("launch").and_then(|b| b.as_bool()).unwrap_or(true)
                && v.get("open").and_then(|b| b.as_bool()).unwrap_or(true);
            let url = hub.mint_boot_url();
            let out = if !should_launch {
                json!({
                    "ok": true,
                    "launched": false,
                    "url": url
                })
            } else {
                let (w, h, _) = *hub.viewport.lock().unwrap();
                let is_landscape = w > h;
                match launch_standalone_deck_window(&url, is_landscape) {
                    Ok(()) => json!({
                        "ok": true,
                        "launched": true,
                        "url": url
                    }),
                    Err(err) => json!({
                        "ok": true,
                        "launched": false,
                        "url": url,
                        "error": err
                    }),
                }
            }
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/stream/reconnect") => {
            // Explicit user Reconnect: the ONLY non-session path that clears `conflict_paused`
            hub.manual_stream_reconnect();
            write_http_response(stream, 200, "application/json", br#"{"ok":true}"#)
                .map_err(|e| (500, e))
        }

        ("GET", "/api/control-gate") | ("GET", "/api/health") => {
            // Nanosecond short-mutex snapshot — NEVER blocks behind a 60s file upload (`X-BUG-P1-07`)
            let ident = hub.session_snapshot();
            let serial = ident.serial;
            let hw_serial = ident.hw_serial;
            let session_epoch = ident.epoch;
            let model = hub.active_model();
            let rom = hub.active_rom();
            let android_version = hub.active_android_version();
            let conn_state = hub.current_conn_state();
            let screen_power_off = hub.screen_power_off.load(Ordering::SeqCst);
            let device_interactive = hub.device_interactive.load(Ordering::SeqCst);
            let rotation_frozen = hub.rotation_frozen.load(Ordering::SeqCst);
            let conflict = hub.current_conflict_json();
            let st = hub.control.lock().unwrap().clone();
            let (phys_w, phys_h, rotation) = *hub.viewport.lock().unwrap();
            // Per-(viewer_id, sessionEpoch, streamGen) renderer readiness (`X-BUG-P1-18`)
            let (renderer_connected, cur_stream_gen) = {
                let s = hub.stream.lock().unwrap();
                (
                    !s.clients.is_empty(),
                    s.latest_stream_init.as_ref().map(|(g, _)| *g).unwrap_or(0),
                )
            };
            let (first_frame_painted, webcodecs) = {
                let rmap = hub.viewer_renderers.lock().unwrap();
                let painted = renderer_connected
                    && rmap.values().any(|r| {
                        r.first_frame_painted
                            && r.session_epoch == session_epoch
                            && (cur_stream_gen == 0
                                || r.stream_gen == 0
                                || r.stream_gen == cur_stream_gen)
                    });
                let wc = if !renderer_connected {
                    Value::Null
                } else if rmap.values().any(|r| r.webcodecs_supported == Some(true)) {
                    json!(true)
                } else if rmap.values().any(|r| r.webcodecs_supported == Some(false)) {
                    json!(false)
                } else {
                    Value::Null
                };
                (painted, wc)
            };
            let native_window = hub
                .overlay_proxy
                .lock()
                .map(|g| g.is_some())
                .unwrap_or(false);
            let j = json!({
                "ok": true,
                "version": env!("CARGO_PKG_VERSION"),
                "serial": serial,
                "hwSerial": hw_serial,
                "model": model,
                "rom": rom,
                "androidVersion": android_version,
                "transport": if serial.is_empty() { "" } else { infer_transport(&serial) },
                "hostOs": host_os_name(),
                "connState": conn_state,
                "sessionEpoch": session_epoch,
                "screenPowerOff": screen_power_off,
                "deviceInteractive": device_interactive,
                "rotationFrozen": rotation_frozen,
                "conflict": conflict,
                "instance_id": hub.instance_id,
                "pid": std::process::id(),
                "mode": st.mode,
                "reason": st.reason,
                "since_epoch_ms": st.since_epoch_ms,
                "owner_pid": st.owner_pid,
                "physW": phys_w,
                "physH": phys_h,
                "rotation": rotation,
                "hubReady": true,
                "nativeWindow": native_window,
                "rendererConnected": renderer_connected,
                "firstFramePainted": first_frame_painted,
                "webcodecsSupported": webcodecs
            })
            .to_string();
            write_http_response(stream, 200, "application/json", j.as_bytes()).map_err(|e| (500, e))
        }

        ("POST", "/api/attention") => {
            // Report the REAL focus outcome (`P1-37`): false when this hub has no native window
            let mut focused = false;
            if let Ok(guard) = hub.overlay_proxy.lock()
                && let Some(proxy) = guard.as_ref()
            {
                focused = proxy
                    .send_event(crate::overlay_win::OverlayCmd::Attention)
                    .is_ok();
            }
            let out = json!({
                "ok": true,
                "focused": focused,
                "nativeWindow": focused,
                "serial": hub.active_serial(),
                "url": hub.mint_boot_url()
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
                let mut focused = false;
                if let Ok(guard) = hub.overlay_proxy.lock()
                    && let Some(proxy) = guard.as_ref()
                {
                    focused = proxy
                        .send_event(crate::overlay_win::OverlayCmd::Attention)
                        .is_ok();
                }
                let out = json!({
                    "ok": true,
                    "serial": target_serial,
                    "port": hub.port,
                    "spawned": false,
                    "focused": focused,
                    "nativeWindow": focused,
                    "url": hub.mint_boot_url()
                })
                .to_string();
                return write_http_response(stream, 200, "application/json", out.as_bytes())
                    .map_err(|e| (500, e));
            }
            if let Some(owner) =
                find_other_live_deck_owner(target_serial, target_hw, &hub.instance_id)
            {
                let focused = focus_existing_live_deck(&owner);
                hub.push_log(
                    "info",
                    if focused {
                        format!(
                            "Focused existing Live Deck window for {} on port {}",
                            owner.serial, owner.port
                        )
                    } else {
                        format!(
                            "Live Deck for {} on port {} has no native window — use Open URL",
                            owner.serial, owner.port
                        )
                    },
                );
                let url = request_boot_url_from(&owner)
                    .unwrap_or_else(|| format!("http://127.0.0.1:{}", owner.port));
                let out = json!({
                    "ok": true,
                    "serial": owner.serial,
                    "port": owner.port,
                    "spawned": false,
                    "focused": focused,
                    "nativeWindow": focused,
                    "url": url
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
            let (focused, native_window, url) = match read_discovery_record(target_serial) {
                Some(rec) if rec.port == outcome.port => {
                    // X-BUG-P1-18: ALWAYS probe real `/api/attention` instead of faking `focused: true`
                    // when `spawned_by_caller`! Give a freshly spawned native overlay a brief grace
                    // window to register its proxy, then report the REAL outcome.
                    let mut res = probe_existing_live_deck_attention(&rec);
                    if outcome.spawned_by_caller && !res.0 {
                        for _ in 0..3 {
                            thread::sleep(Duration::from_millis(150));
                            res = probe_existing_live_deck_attention(&rec);
                            if res.0 {
                                break;
                            }
                        }
                    }
                    let url = request_boot_url_from(&rec)
                        .unwrap_or_else(|| format!("http://127.0.0.1:{}", outcome.port));
                    (res.0, res.1, url)
                }
                _ => (false, false, format!("http://127.0.0.1:{}", outcome.port)),
            };
            let out = json!({
                "ok": true,
                "serial": target_serial,
                "port": outcome.port,
                "spawned": outcome.spawned_by_caller,
                "focused": focused,
                "nativeWindow": native_window,
                "url": url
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
            // X-P0-03: fence `/api/wifi/enable` on `(sessionEpoch, expectedSerial)` and only
            // auto-switch stream after `wifi_enable_and_connect` if `sessionEpoch` is still current!
            let ident = hub.session_snapshot();
            let expected_serial_opt = v
                .get("expectedSerial")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if v.get("sessionEpoch").is_some_and(|val| !val.is_null()) {
                if let Err(err) =
                    validate_session_request(&ident, v.get("sessionEpoch"), expected_serial_opt)
                {
                    let (status, body) = err.status_and_body();
                    return write_http_response(
                        stream,
                        status,
                        "application/json",
                        body.to_string().as_bytes(),
                    )
                    .map_err(|e| (500, e));
                }
            } else if let Some(exp) = expected_serial_opt
                && (ident.transitioning || exp != ident.serial)
            {
                let err = SessionLeaseError::Stale {
                    current_epoch: ident.epoch,
                    active_serial: ident.serial.clone(),
                };
                let (status, body) = err.status_and_body();
                return write_http_response(
                    stream,
                    status,
                    "application/json",
                    body.to_string().as_bytes(),
                )
                .map_err(|e| (500, e));
            }
            let start_epoch = ident.epoch;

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
                None => expected_serial_opt
                    .map(String::from)
                    .unwrap_or_else(|| ident.serial.clone()),
            };
            if target_serial.is_empty() {
                return Err((400, "No active USB device selected for Wi-Fi enable".into()));
            }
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
                if hub.current_session_epoch() != start_epoch {
                    switch_error = Some(
                        "Active device session changed while enabling Wi-Fi; skipped auto-switch"
                            .into(),
                    );
                } else {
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

        ("POST", "/api/wifi/disable-tcpip") => {
            // Separate "disconnect host" from "disable the device's legacy TCP 5555 listener"
            // (`adb usb`) so a failed/abandoned Wi-Fi session never leaves 5555 open (`P1-37`).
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
            let msg = crate::adb_ops::wifi_disable_device_tcpip(&target_serial).map_err(|e| {
                hub.push_log(
                    "error",
                    format!("Disable TCP 5555 on {} failed: {}", target_serial, e),
                );
                (502, e)
            })?;
            hub.push_log(
                "info",
                format!("Disabled device TCP listener on {}: {}", target_serial, msg),
            );
            if let Ok(devs) = list_adb_devices_detailed(true) {
                hub.broadcast_devices_update(&devs);
            }
            let out = json!({ "ok": true, "serial": target_serial, "message": msg }).to_string();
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
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
            let serial = lease.serial.clone();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;
            let raw = client
                .request(&format!(
                    "stream_config\t{}\t{}\t{}",
                    max_edge, bitrate, fps
                ))
                .map_err(|e| (502, e))?;
            let ack = check_agent_ok(&raw).map_err(|e| (502, e))?;
            drop(lease);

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
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
            // Accept both `mode` and `power` (`[CONTRACT-X74]` / `X-UX-P1-09`); works whenever
            // command channel is connected regardless of video stream state!
            let mode = v
                .get("mode")
                .or_else(|| v.get("power"))
                .and_then(|s| s.as_str())
                .map(str::trim)
                .unwrap_or("");
            if !matches!(mode, "off" | "on") {
                return Err((
                    400,
                    "Invalid display power `mode`; expected 'off' or 'on'".into(),
                ));
            }
            let serial = lease.serial.clone();
            let lease_epoch = lease.epoch;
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
            let interactive = ack
                .get("interactive")
                .and_then(|b| b.as_bool())
                .unwrap_or_else(|| hub.device_interactive.load(Ordering::SeqCst));
            // X-BUG-P1-11: fence state mutation & broadcast on `(serial, sessionEpoch)` BEFORE dropping lease!
            if session_still_current(hub, &serial, lease_epoch) {
                hub.screen_power_off.store(off, Ordering::SeqCst);
                hub.device_interactive.store(interactive, Ordering::SeqCst);
                hub.broadcast_text(
                    &json!({
                        "type": "display_power",
                        "off": off,
                        "deviceInteractive": interactive,
                        "serial": serial,
                        "sessionEpoch": lease_epoch
                    })
                    .to_string(),
                );
            }
            drop(lease);
            if !off && session_still_current(hub, &serial, lease_epoch) {
                hub.request_upstream_idr();
            }
            hub.push_log(
                "info",
                if off {
                    "Physical phone screen turned OFF (mirroring active)"
                } else {
                    "Physical phone screen turned ON"
                },
            );
            let out = json!({
                "ok": true,
                "mode": mode,
                "off": off,
                "deviceInteractive": interactive,
                "serial": serial,
                "sessionEpoch": lease_epoch
            })
            .to_string();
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
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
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
            let serial = lease.serial.clone();
            let lease_epoch = lease.epoch;
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;
            let raw = client
                .request(&format!("rotate\t{}", mode))
                .map_err(|e| (502, e))?;
            let mut ack = check_agent_ok(&raw).map_err(|e| (502, e))?;
            let rot_frozen = ack
                .get("rotationFrozen")
                .and_then(|b| b.as_bool())
                .unwrap_or(mode != "auto");
            if session_still_current(hub, &serial, lease_epoch) {
                hub.rotation_frozen.store(rot_frozen, Ordering::SeqCst);
                hub.broadcast_text(
                    &json!({
                        "type": "rotation_state",
                        "rotationFrozen": rot_frozen,
                        "serial": serial,
                        "sessionEpoch": lease_epoch
                    })
                    .to_string(),
                );
            }
            drop(lease);
            if let Some(obj) = ack.as_object_mut() {
                obj.insert("ok".into(), json!(true));
                obj.insert("mode".into(), json!(mode));
                obj.insert("rotationFrozen".into(), json!(rot_frozen));
            }
            hub.push_log("info", format!("Display rotate -> {}", mode));
            write_http_response(stream, 200, "application/json", ack.to_string().as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/display/statusbar") => {
            let v: Value = if body_str.trim().is_empty() {
                json!({ "action": "expand" })
            } else {
                serde_json::from_str(body_str)
                    .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?
            };
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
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
            let serial = lease.serial.clone();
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
                // X-P2-07: use non-persisting `ApplyPinned` so prefs aren't double-written on disk
                let _ = proxy.send_event(crate::overlay_win::OverlayCmd::ApplyPinned(pinned));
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
                .or_else(|| v.get("owner"))
                .and_then(|s| s.as_str())
                .unwrap_or("agent")
                .to_string();
            if !matches!(mode.as_str(), "agent" | "user" | "handoff") {
                return Err((400, format!("Invalid control mode '{}'", mode)));
            }
            let expected_serial = v
                .get("expectedSerial")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let require_epoch =
                is_ui_caller || v.get("caller").and_then(|s| s.as_str()) == Some("ui");

            // X-P0-03 & X-BUG-P1-07: validate under short non-blocking mutex (NEVER behind upload I/O!)
            let ident = hub.session_snapshot();
            let expected_hw = if !require_epoch
                && v.get("sessionEpoch").is_none_or(|val| val.is_null())
                && expected_serial.is_some_and(|exp| exp != ident.serial)
                && !ident.hw_serial.is_empty()
            {
                expected_serial.and_then(resolve_hw_serial_for_gate)
            } else {
                None
            };
            if let Err(err) = validate_control_request(
                &ident,
                v.get("sessionEpoch"),
                expected_serial,
                expected_hw.as_deref(),
                require_epoch,
            ) {
                let (status, body) = err.status_and_body();
                return write_http_response(
                    stream,
                    status,
                    "application/json",
                    body.to_string().as_bytes(),
                )
                .map_err(|e| (500, e));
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
            let serial = ident.serial.clone();
            let hw_serial = ident.hw_serial.clone();
            let session_epoch = ident.epoch;

            // X-BUG-P1-15: write & verify disk gate FIRST (fail closed before mutating in-memory gate!)
            {
                let mut guard = hub.control.lock().unwrap();
                if !session_still_current(hub, &serial, session_epoch) {
                    let cur = hub.session_snapshot();
                    let body = SessionLeaseError::Stale {
                        current_epoch: cur.epoch,
                        active_serial: cur.serial,
                    }
                    .status_and_body()
                    .1;
                    return write_http_response(
                        stream,
                        409,
                        "application/json",
                        body.to_string().as_bytes(),
                    )
                    .map_err(|e| (500, e));
                }
                if !serial.is_empty() {
                    persist_control_gate_state(&serial, &hw_serial, &new_state)
                        .map_err(|e| (500, e))?;
                }
                *guard = new_state.clone();
            }

            // X-BUG-P1-05: on human takeover, send fast `<1ms` `abort_input` so any in-flight automated swipe cancels immediately
            if mode == "user" && !serial.is_empty() && hub.current_conn_state() == "connected" {
                send_abort_input_fast(&serial, hub.privilege);
            }

            // X-BUG-P1-17: compute `delivered_via` truthfully — never fake `"overlay"` when absent!
            let mut delivered_via: Vec<&str> = Vec::new();
            if mode == "handoff" {
                if let Ok(guard) = hub.overlay_proxy.lock()
                    && let Some(proxy) = guard.as_ref()
                    && proxy
                        .send_event(crate::overlay_win::OverlayCmd::Attention)
                        .is_ok()
                {
                    delivered_via.push("overlay");
                }
                if !hub.stream.lock().unwrap().clients.is_empty() {
                    delivered_via.push("browser_viewer");
                }
                if !serial.is_empty()
                    && crate::adb_ops::post_android_handoff_notification(&serial, &reason)
                {
                    delivered_via.push("android_notification");
                }
                if delivered_via.is_empty() {
                    delivered_via.push("none");
                }
            } else {
                if hub
                    .overlay_proxy
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false)
                {
                    delivered_via.push("overlay");
                }
                if !hub.stream.lock().unwrap().clients.is_empty() {
                    delivered_via.push("browser_viewer");
                }
                if delivered_via.is_empty() {
                    delivered_via.push("none");
                }
                if mode == "agent" && !serial.is_empty() {
                    // Always clear any lingering Android handoff notification on resume (`R2-P1-13`)
                    crate::adb_ops::cancel_android_handoff_notification(&serial);
                }
            }

            let ws_msg = json!({
                "type": "control_state",
                "mode": mode,
                "reason": reason,
                "since_epoch_ms": since,
                "serial": serial,
                "sessionEpoch": session_epoch
            })
            .to_string();
            hub.broadcast_text(&ws_msg);

            let resp = json!({
                "ok": true,
                "serial": serial,
                "sessionEpoch": session_epoch,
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
            // X-Ray is device-scoped: lease the session so coordinates can never be scanned on
            // Phone A and then cached for Phone B (`P0-01`).
            let lease = if method == "GET" {
                lease_from_query(stream, hub, raw_path)?
            } else {
                let v: Value = serde_json::from_str(body_str)
                    .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
                lease_from_body(stream, hub, &v)?
            };
            let Some(lease) = lease else {
                return Ok(());
            };
            let t0 = Instant::now();
            let serial = lease.serial.clone();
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
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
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
            let serial = lease.serial.clone();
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
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
            let op = v.get("op").and_then(|s| s.as_str()).unwrap_or("");
            // Serialize all device input injections per hub so concurrent HTTP workers never
            // reorder touch down/move/up or fast keystrokes (`R2-P1-07`). The session lease taken
            // above is held across dispatch, so a switch can never redirect this input (`P0-01`).
            let _input_guard = hub.input_lock.lock().unwrap();
            let serial = lease.serial.clone();
            let lease_epoch = lease.epoch;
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
                    // X-BUG-P1-05: preempt any in-flight automated swipe in <1ms on human pointer-down
                    if action == "down" {
                        let _ = client.request_with_timeout("abort_input", 150);
                    }
                    let r = client
                        .request(&format!("touch\t{}\t{:.1}\t{:.1}", action, x, y))
                        .map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    // X-P2-11: track active touch pointer so device-switch drain can emit `touch cancel`
                    match action {
                        "down" | "move" => {
                            *hub.active_touch_pointer.lock().unwrap() =
                                Some((serial.clone(), x, y));
                        }
                        _ => {
                            *hub.active_touch_pointer.lock().unwrap() = None;
                        }
                    }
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
                    let meta = match v.get("meta") {
                        None | Some(Value::Null) => 0i32,
                        Some(mv) => {
                            let m = mv
                                .as_i64()
                                .ok_or_else(|| (400, "Invalid integer `meta`".to_string()))?;
                            i32::try_from(m)
                                .ok()
                                .filter(|&x| x >= 0)
                                .ok_or_else(|| (400, format!("Out-of-range key `meta` {}", m)))?
                        }
                    };
                    let cmd = if meta != 0 {
                        format!("key\t{}\t{}", kc, meta)
                    } else {
                        format!("key\t{}", kc)
                    };
                    let r = client.request(&cmd).map_err(|e| (502, e))?;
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
                        && session_still_current(hub, &serial, lease_epoch)
                    {
                        hub.screen_power_off.store(false, Ordering::SeqCst);
                        hub.device_interactive.store(true, Ordering::SeqCst);
                        hub.broadcast_text(
                            &json!({
                                "type": "display_power",
                                "off": false,
                                "deviceInteractive": true,
                                "serial": serial,
                                "sessionEpoch": lease_epoch
                            })
                            .to_string(),
                        );
                    }
                    let r = client.request("wake").map_err(|e| (502, e))?;
                    check_agent_ok(&r).map_err(|e| (502, e))?;
                    if session_still_current(hub, &serial, lease_epoch) {
                        hub.device_interactive.store(true, Ordering::SeqCst);
                    }
                    // Immediately nudge ScreenStreamer for a fresh IDR (and start the pump if
                    // stopped while visible viewers exist) so waking paints the screen right away.
                    hub.request_upstream_idr();
                    r
                }
                _ => {
                    return Err((400, format!("Unsupported input op '{}'", op)));
                }
            };

            write_http_response(stream, 200, "application/json", resp.as_bytes())
                .map_err(|e| (500, e))
        }

        ("GET", "/api/clipboard") => {
            let Some(lease) = lease_from_query(stream, hub, raw_path)? else {
                return Ok(());
            };
            let serial = lease.serial.clone();
            // Explicit error / empty status (`P1-22`): never map helper failures to "" success
            let clip_err = |stream: &mut TcpStream, code: &str, msg: String| {
                let body = json!({ "ok": false, "code": code, "error": msg }).to_string();
                write_http_response(stream, 502, "application/json", body.as_bytes())
                    .map_err(|e| (500, e))
            };
            let mut client = match DaemonClient::connect_or_spawn(Some(&serial), hub.privilege) {
                Ok(c) => c,
                Err(e) => return clip_err(stream, "CLIPBOARD_UNAVAILABLE", e),
            };
            let raw = match client.request_with_timeout("clip_get", 5000) {
                Ok(r) => r,
                Err(e) => return clip_err(stream, "CLIPBOARD_UNAVAILABLE", e),
            };
            drop(lease);
            let val = match check_agent_ok(&raw) {
                Ok(v) => v,
                Err(e) => return clip_err(stream, "CLIPBOARD_ERROR", e),
            };
            let Some(text) = val.get("text").and_then(|s| s.as_str()) else {
                return clip_err(
                    stream,
                    "CLIPBOARD_ERROR",
                    "Device clipboard helper returned no text".into(),
                );
            };
            let timestamp = val.get("timestamp").and_then(|n| n.as_u64()).unwrap_or(0);
            let has_non_text = val
                .get("hasNonText")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            let out = json!({
                "ok": true,
                "text": text,
                "empty": text.is_empty(),
                "timestamp": timestamp,
                "hasNonText": has_non_text
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/clipboard") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let text = v
                .get("text")
                .and_then(|s| s.as_str())
                .ok_or_else(|| (400, "Missing string `text`".to_string()))?;
            if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return Err((413, "Clipboard text exceeds 256 KiB limit".into()));
            }
            let paste = v.get("paste").and_then(|b| b.as_bool()).unwrap_or(false);
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
            // X-UX-P1-08: pasting into the phone requires human control (`user` or `handoff`)
            if paste {
                let ctrl_mode = hub.control.lock().unwrap().mode.clone();
                if ctrl_mode != "user" && ctrl_mode != "handoff" {
                    let body = json!({
                        "ok": false,
                        "code": "HUMAN_CONTROL_REQUIRED",
                        "error": "Clipboard paste requires human control (`user` or `handoff` mode)"
                    })
                    .to_string();
                    return write_http_response(stream, 409, "application/json", body.as_bytes())
                        .map_err(|e| (500, e));
                }
            }

            let _input_guard = hub.input_lock.lock().unwrap();
            let serial = lease.serial.clone();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), hub.privilege)
                .map_err(|e| (502, e))?;
            let b64 = base64_encode(text.as_bytes());
            let r1 = client
                .request_with_timeout(&format!("clip_set\t{}", b64), 8000)
                .map_err(|e| (502, e))?;
            check_agent_ok(&r1).map_err(|e| (502, e))?;
            if paste {
                let r2 = client.request("key\t279").map_err(|e| (502, e))?;
                check_agent_ok(&r2).map_err(|e| (502, e))?;
            }
            let out = json!({ "ok": true, "pasted": paste }).to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/file/upload") => {
            let v: Value = serde_json::from_str(body_str)
                .map_err(|e| (400, format!("Invalid JSON body: {}", e)))?;
            let raw_filename = v
                .get("filename")
                .or_else(|| v.get("fileName"))
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let mime = v
                .get("mimeType")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let target_dir = v
                .get("targetDir")
                .and_then(|s| s.as_str())
                .unwrap_or("auto");
            let raw_b64_full = v
                .get("dataBase64")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "Missing non-empty `dataBase64`".to_string()))?;
            let (data_url_mime, raw_b64) = match raw_b64_full.split_once(";base64,") {
                Some((prefix, rest)) if prefix.starts_with("data:") => {
                    (prefix.strip_prefix("data:").filter(|m| !m.is_empty()), rest)
                }
                _ => (None, raw_b64_full),
            };
            let effective_mime = mime.or(data_url_mime);

            // Derive the extension from the MIME type (`image/jpeg -> .jpg`, `image/webp -> .webp`)
            let clean_name = apply_mime_extension(
                &sanitize_upload_filename(raw_filename, now_epoch_ms()),
                effective_mime,
            );
            let remote_dir =
                resolve_upload_target_dir(target_dir, &clean_name).map_err(|e| (400, e))?;
            let raw_bytes = crate::adb_ops::base64_decode(raw_b64)
                .map_err(|e| (400, format!("Invalid `dataBase64`: {}", e)))?;
            if raw_bytes.is_empty() {
                return Err((400, "Uploaded file is empty".into()));
            }
            if raw_bytes.len() > MAX_FILE_UPLOAD_RAW_BYTES {
                return Err((413, "Uploaded file exceeds 25 MiB limit".into()));
            }

            // Exclusive random private temp file, held (RAII) until `adb push` finishes (`P1-28`)
            let tmp = UploadTempFile::create(&raw_bytes).map_err(|e| (500, e))?;
            let tmp_str = tmp
                .path
                .to_str()
                .ok_or_else(|| (500, "Temp upload path is not valid UTF-8".to_string()))?
                .to_string();

            // Non-blocking RAII session lease across mkdir + temp push + atomic no-clobber rename (`P0-01` / `X-BUG-P1-07`)
            let Some(lease) = lease_from_body(stream, hub, &v)? else {
                return Ok(());
            };
            let serial = lease.serial.clone();
            crate::adb_ops::run_adb_timeout(
                &["-s", &serial, "shell", "mkdir", "-p", remote_dir],
                4000,
            )
            .map_err(|e| (502, format!("Failed creating {}: {}", remote_dir, e)))?;

            // X-BUG-P1-02: push to a unique `.droiddom_tmp_<rand>` remote path without redundant scan,
            // then under per-(serial, remote_dir) mutex perform atomic no-clobber `[ ! -e "$dst" ] && mv`!
            let remote_tmp_path =
                format!("{}/.droiddom_tmp_{}", remote_dir, generate_random_hex_128());
            let mut remote_tmp_guard =
                RemoteTempCleanupGuard::new(serial.clone(), remote_tmp_path.clone());
            crate::adb_ops::file_push_ex(Some(&serial), &tmp_str, Some(&remote_tmp_path), false)
                .map_err(|e| (502, format!("Failed pushing file to device: {}", e)))?;
            drop(tmp);

            let (final_name, remote_path) = {
                let dir_lock = upload_dir_mutex(&serial, remote_dir);
                let _dir_guard = dir_lock.lock().unwrap();
                let mut existing =
                    list_remote_dir_names(&serial, remote_dir).map_err(|e| (502, e))?;
                let mut placed: Option<(String, String)> = None;
                for _ in 0..32 {
                    let cand = dedupe_upload_name(&clean_name, &existing);
                    let dst = format!("{}/{}", remote_dir, cand);
                    let mv_cmd = format!(
                        "if [ ! -e '{}' ]; then mv '{}' '{}' && echo DROIDDOM_MV_OK; else echo DROIDDOM_MV_EXISTS; fi",
                        dst, remote_tmp_path, dst
                    );
                    let out = crate::adb_ops::run_adb_timeout(
                        &["-s", &serial, "shell", &mv_cmd],
                        4000,
                    )
                    .map_err(|e| (502, format!("Failed finalizing upload {}: {}", dst, e)))?;
                    if out.contains("DROIDDOM_MV_OK") {
                        remote_tmp_guard.disarm();
                        placed = Some((cand, dst));
                        break;
                    } else if out.contains("DROIDDOM_MV_EXISTS") {
                        existing.insert(cand);
                    } else {
                        return Err((
                            502,
                            format!("Failed moving upload into {}: {}", dst, out.trim()),
                        ));
                    }
                }
                placed.ok_or_else(|| {
                    (
                        502,
                        format!(
                            "Could not reserve a unique filename in {} after retries",
                            remote_dir
                        ),
                    )
                })?
            };
            let renamed = final_name != clean_name;

            // X-BUG-P1-24: single real Android 10+ media scan via agent `scan_media` (with `content call` fallback)
            let (media_scanned, media_scan_uri, media_scan_error) =
                scan_uploaded_media(&serial, hub.privilege, &remote_path);
            drop(lease);

            hub.push_log(
                "info",
                format!(
                    "Uploaded {} ({} bytes) -> {}{}",
                    final_name,
                    raw_bytes.len(),
                    remote_path,
                    if media_scanned {
                        ""
                    } else {
                        " (media scan not confirmed)"
                    }
                ),
            );
            let out = json!({
                "ok": true,
                "serial": serial,
                "remotePath": remote_path,
                "fileName": final_name,
                "renamed": renamed,
                "bytes": raw_bytes.len(),
                "mimeType": effective_mime,
                "mediaScanned": media_scanned,
                "mediaScanUri": media_scan_uri,
                "mediaScanError": media_scan_error
            })
            .to_string();
            write_http_response(stream, 200, "application/json", out.as_bytes())
                .map_err(|e| (500, e))
        }

        ("POST", "/api/shutdown") => {
            let v = serde_json::from_str::<Value>(body_str).unwrap_or_else(|_| json!({}));
            let caller_agent = v.get("caller").and_then(|c| c.as_str()) == Some("agent");
            let user_dismissed = !caller_agent
                && v.get("user_dismissed")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
            // Agents may never close a deck while a human holds control (`P0-07`)
            if caller_agent {
                let st = hub.control.lock().unwrap().clone();
                if st.mode == "user" || st.mode == "handoff" {
                    let body = json!({
                        "ok": false,
                        "code": "HUMAN_IN_CONTROL",
                        "mode": st.mode,
                        "reason": st.reason,
                        "error": "Human takeover/handoff is active; agent shutdown refused. The user must click Resume first."
                    })
                    .to_string();
                    return write_http_response(stream, 409, "application/json", body.as_bytes())
                        .map_err(|e| (500, e));
                }
            }
            // Run serialized cleanup FIRST (screen restore + rotation thaw + gate + discovery + forward removal),
            // emit HTTP 200 AFTER cleanup finishes with TRUTHFUL `displayRestored` (`X-BUG-P1-16`), THEN trigger Tao exit!
            let display_restored = hub.graceful_shutdown(user_dismissed);
            let warning = if display_restored {
                Value::Null
            } else {
                json!(
                    "Physical phone screen power could not be confirmed restored; press the power button or run `droiddom screen on`."
                )
            };
            let out = json!({
                "ok": true,
                "stopped": true,
                "status": "stopped",
                "port": hub.port,
                "displayRestored": display_restored,
                "warning": warning
            })
            .to_string();
            let _ = write_http_response(stream, 200, "application/json", out.as_bytes());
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
    let init_snap = hub.session_snapshot();
    let init_serial = init_snap.serial.clone();
    let init_conn_state = hub.current_conn_state();
    let init_session_epoch = init_snap.epoch;
    let mut sent_live_info = false;
    if init_conn_state == "connected"
        && !init_serial.is_empty()
        && let Ok(mut dclient) = DaemonClient::connect_or_spawn(Some(&init_serial), hub.privilege)
        && let Ok(info_str) = dclient.request("info")
        && let Ok(mut v) = serde_json::from_str::<Value>(&info_str)
        && session_still_current(&hub, &init_serial, init_session_epoch)
    {
        // X-BUG-P1-11: fence WS init state updates under `(serial, sessionEpoch)` so a stale
        // `info` from Phone A can NEVER overwrite Phone B's `screen_power_off` or viewport!
        if let Some(off) = v.get("screenPowerOff").and_then(|b| b.as_bool()) {
            hub.screen_power_off.store(off, Ordering::SeqCst);
        }
        if let Some(interactive) = v.get("interactive").and_then(|b| b.as_bool()) {
            hub.device_interactive.store(interactive, Ordering::SeqCst);
        }
        if let Some(rot_frozen) = v.get("rotationFrozen").and_then(|b| b.as_bool()) {
            hub.rotation_frozen.store(rot_frozen, Ordering::SeqCst);
        }
        let cur_conflict = hub.current_conflict_json();
        if let Some(obj) = v.as_object_mut() {
            obj.insert("type".into(), json!("device_info"));
            obj.insert("serial".into(), json!(init_serial));
            obj.insert("transport".into(), json!(infer_transport(&init_serial)));
            obj.insert("hwSerial".into(), json!(init_snap.hw_serial));
            obj.insert("hostOs".into(), json!(host_os_name()));
            obj.insert("connState".into(), json!(init_conn_state));
            obj.insert("sessionEpoch".into(), json!(init_session_epoch));
            obj.entry("androidVersion".to_string())
                .or_insert_with(|| json!(hub.active_android_version()));
            obj.entry("screenPowerOff".to_string())
                .or_insert_with(|| json!(hub.screen_power_off.load(Ordering::SeqCst)));
            obj.insert(
                "deviceInteractive".into(),
                json!(hub.device_interactive.load(Ordering::SeqCst)),
            );
            obj.insert(
                "rotationFrozen".into(),
                json!(hub.rotation_frozen.load(Ordering::SeqCst)),
            );
            obj.insert("conflict".into(), cur_conflict);
        }
        if let (Some(w), Some(h)) = (
            v.get("screenW").and_then(|n| n.as_u64()),
            v.get("screenH").and_then(|n| n.as_u64()),
        ) && session_still_current(&hub, &init_serial, init_session_epoch)
        {
            let rot = v.get("rotation").and_then(|n| n.as_i64()).unwrap_or(0) as i32;
            hub.update_viewport_and_notify_overlay(w as u32, h as u32, rot);
        }
        client.push_control(encode_ws_frame(0x81, v.to_string().as_bytes()));
        sent_live_info = true;
    }

    let cur_snap = hub.session_snapshot();
    let cur_serial = cur_snap.serial;
    let cur_hw_serial = cur_snap.hw_serial;
    let cur_epoch = cur_snap.epoch;
    let cur_conn_state = hub.current_conn_state();
    if !sent_live_info {
        let (pw, ph, rot) = *hub.viewport.lock().unwrap();
        let fallback_info = json!({
            "type": "device_info",
            "serial": cur_serial,
            "model": hub.active_model(),
            "rom": hub.active_rom(),
            "androidVersion": hub.active_android_version(),
            "transport": if cur_serial.is_empty() { "" } else { infer_transport(&cur_serial) },
            "hwSerial": cur_hw_serial,
            "hostOs": host_os_name(),
            "connState": cur_conn_state,
            "sessionEpoch": cur_epoch,
            "screenPowerOff": hub.screen_power_off.load(Ordering::SeqCst),
            "deviceInteractive": hub.device_interactive.load(Ordering::SeqCst),
            "rotationFrozen": hub.rotation_frozen.load(Ordering::SeqCst),
            "conflict": hub.current_conflict_json(),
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
            "since_epoch_ms": st.since_epoch_ms,
            "serial": cur_serial,
            "sessionEpoch": cur_epoch
        })
        .to_string();
        client.push_control(encode_ws_frame(0x81, ctrl_msg.as_bytes()));
    }
    {
        let conn_msg = json!({
            "type": "connection_state",
            "state": cur_conn_state,
            "serial": cur_serial,
            "sessionEpoch": cur_epoch,
            "message": if cur_conn_state == "waiting_for_device" {
                if cur_serial.is_empty() {
                    "No device connected — plug in USB or pair Wi-Fi ADB in Devices & Wi-Fi"
                } else {
                    "Device disconnected — waiting to reconnect..."
                }
            } else if cur_conn_state == "reconnecting" {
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
            "off": hub.screen_power_off.load(Ordering::SeqCst),
            "deviceInteractive": hub.device_interactive.load(Ordering::SeqCst),
            "rotationFrozen": hub.rotation_frozen.load(Ordering::SeqCst),
            "serial": cur_serial,
            "sessionEpoch": cur_epoch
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
                        "renderer_state" => {
                            // Per-(viewer_id, sessionEpoch, streamGen) renderer readiness (`X-BUG-P1-18`)
                            let rep_epoch = v
                                .get("sessionEpoch")
                                .and_then(|n| n.as_u64())
                                .unwrap_or_else(|| hub.current_session_epoch());
                            let rep_gen = v
                                .get("streamGen")
                                .or_else(|| v.get("gen"))
                                .and_then(|n| n.as_u64())
                                .and_then(|n| u16::try_from(n).ok())
                                .unwrap_or_else(|| {
                                    hub.stream
                                        .lock()
                                        .unwrap()
                                        .latest_stream_init
                                        .as_ref()
                                        .map(|(g, _)| *g)
                                        .unwrap_or(0)
                                });
                            let mut rmap = hub.viewer_renderers.lock().unwrap();
                            let entry = rmap.entry(client.id).or_default();
                            if let Some(wc) = v.get("webcodecs").and_then(|b| b.as_bool()) {
                                entry.webcodecs_supported = Some(wc);
                            }
                            if let Some(painted) =
                                v.get("firstFramePainted").and_then(|b| b.as_bool())
                            {
                                entry.first_frame_painted = painted;
                                entry.session_epoch = rep_epoch;
                                entry.stream_gen = rep_gen;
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
        let (pump_serial, pump_session_epoch, pump_video_port, err_reason) =
            run_shared_video_pump_inner(&pump_hub, my_epoch);

        enum PumpExitAction {
            None,
            Restart(u64),
            BroadcastStreamError(String, String),
            SmartRecover(String, String),
        }

        let conflict_paused = pump_hub.is_conflict_paused();
        let connected_same_session = pump_hub.current_conn_state() == "connected"
            && session_still_current(&pump_hub, &pump_serial, pump_session_epoch);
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
                    PumpExitAction::SmartRecover(err_code, err_msg)
                }
            } else if connected_same_session {
                // Intentional stop overlapped with a viewer becoming visible: restart through the
                // single admission helper so a tripped circuit breaker is respected (`P1-17`).
                pump_hub
                    .maybe_start_video_pump_locked(&mut st, conflict_paused)
                    .map(PumpExitAction::Restart)
                    .unwrap_or(PumpExitAction::None)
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
                if !session_still_current(&pump_hub, &pump_serial, pump_session_epoch) {
                    return;
                }
                pump_hub.push_log("error", format!("Stream error ({}): {}", err_code, err_msg));
                let payload = json!({
                    "type": "stream_error",
                    "error": err_code,
                    "message": err_msg
                })
                .to_string();
                pump_hub.broadcast_text(&payload);
            }
            PumpExitAction::SmartRecover(err_code, err_msg) => {
                handle_pump_drop_recovery(
                    &pump_hub,
                    &pump_serial,
                    pump_session_epoch,
                    my_epoch,
                    pump_video_port,
                    &err_code,
                    &err_msg,
                );
            }
        }
    });
}

/// `true` while `(serial, epoch)` is still the committed, non-transitioning active session.
fn session_still_current(hub: &LiveHub, serial: &str, epoch: u64) -> bool {
    let s = hub.session_snapshot();
    s.epoch == epoch && s.serial == serial && !s.transitioning
}

fn pump_still_current(hub: &LiveHub, serial: &str, session_epoch: u64, pump_epoch: u64) -> bool {
    session_still_current(hub, serial, session_epoch)
        && hub.stream.lock().unwrap().pump_epoch == pump_epoch
}

/// Runs `commit` under the transition lock ONLY if `(serial, epoch)` is still the active session
/// (`P1-12`): stale pumps / recovery threads can never mutate a newer session's forward, prefs,
/// geometry or connection state. `commit` must not take `device_switch_lock` itself.
fn commit_if_session_current<F: FnOnce()>(
    hub: &LiveHub,
    serial: &str,
    epoch: u64,
    commit: F,
) -> bool {
    let _transition_guard = hub.device_switch_lock.lock().unwrap();
    if hub.shutdown_flag.load(Ordering::SeqCst) || !session_still_current(hub, serial, epoch) {
        return false;
    }
    commit();
    true
}

/// Runs `commit` under `device_switch_lock` ONLY if `(serial, session_epoch, pump_epoch)` is still
/// current (`X-BUG-P1-13`): prevents a stale pump recovery from mutating `stream_health` or
/// invalidating a newer session's freshly created forward/token.
fn commit_if_pump_current<R, F: FnOnce() -> R>(
    hub: &LiveHub,
    serial: &str,
    session_epoch: u64,
    pump_epoch: u64,
    commit: F,
) -> Option<R> {
    let _transition_guard = hub.device_switch_lock.lock().unwrap();
    if hub.shutdown_flag.load(Ordering::SeqCst)
        || !pump_still_current(hub, serial, session_epoch, pump_epoch)
    {
        return None;
    }
    Some(commit())
}

/// Smart `VIDEO_EOF` / `VIDEO_STALL` / `CONNECT_FAILED` recovery:
/// - Checks ADB device status first so we NEVER nuke a healthy daemon/forward when a phone is still online.
/// - Applies exponential backoff (`450ms`, `1200ms`) and trips a circuit breaker after 3 rapid drops within 10s.
/// - Every `stream_health` update, cache invalidation, and state commit is fenced on `(serial, session_epoch, pump_epoch)` (`X-BUG-P1-13`).
fn handle_pump_drop_recovery(
    hub: &Arc<LiveHub>,
    pump_serial: &str,
    pump_session_epoch: u64,
    my_pump_epoch: u64,
    pump_video_port: u16,
    err_code: &str,
    err_msg: &str,
) {
    if hub.shutdown_flag.load(Ordering::SeqCst)
        || !pump_still_current(hub, pump_serial, pump_session_epoch, my_pump_epoch)
    {
        return;
    }

    if let Some(owner) = hub.competing_discovery_owner(pump_serial) {
        commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
            hub.pause_for_competing_owner(pump_serial, &owner);
        });
        return;
    }

    // Check actual ADB transport state BEFORE deciding whether device disconnected or stream merely dropped
    let adb_devices = list_adb_devices_detailed(false);
    let adb_state = adb_devices.as_ref().ok().and_then(|devs| {
        devs.iter()
            .find(|d| d.serial == pump_serial)
            .map(|d| d.state.as_str())
    });

    // Case A: Device is actually missing / offline / unauthorized -> transition to hot-plug watcher
    if adb_state != Some("device") {
        let reason_code = match adb_state {
            Some("unauthorized") => "unauthorized",
            Some(_) => "offline",
            None => "unplugged",
        };
        hub.enter_waiting_for_device(pump_serial, pump_session_epoch, reason_code, err_msg);
        return;
    }

    // Case B: Device is STILL online ("device") in ADB — fence `stream_health.record_online_drop`
    // under `(serial, session_epoch, pump_epoch)` (`X-BUG-P1-13`) so a stale pump never trips
    // the new device's circuit breaker!
    let Some(decision) =
        commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
            hub.stream_health
                .lock()
                .unwrap()
                .record_online_drop(Instant::now())
        })
    else {
        return;
    };

    match decision {
        RapidEofDecision::CircuitBreak => {
            commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
                let message = "Video stream closed repeatedly while device stayed online (another DroidDOM/scrcpy session may be connected). Click Reconnect to retry.";
                *hub.conflict_reason.lock().unwrap() = Some(StreamConflictInfo {
                    kind: "rapid_eof".into(),
                    message: message.to_string(),
                    owner_port: None,
                    owner_serial: None,
                });
                hub.push_log(
                    "warn",
                    format!(
                        "Video stream closed repeatedly while {} stayed online ({}: {}) — pausing auto-reconnect.",
                        pump_serial, err_code, err_msg
                    ),
                );
                let payload = json!({
                    "type": "stream_error",
                    "error": "STREAM_CONFLICT",
                    "kind": "rapid_eof",
                    "message": message
                })
                .to_string();
                hub.broadcast_text(&payload);
            });
        }
        RapidEofDecision::RetryAfter(backoff) => {
            let announced =
                commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
                    hub.set_conn_state("reconnecting");
                    hub.broadcast_text(
                        &json!({
                            "type": "connection_state",
                            "state": "reconnecting",
                            "serial": pump_serial,
                            "sessionEpoch": pump_session_epoch,
                            "message": format!("Reconnecting stream for {}…", pump_serial)
                        })
                        .to_string(),
                    );
                    hub.push_log(
                        "warn",
                        format!(
                            "Video stream dropped while {} is online ({}: {}) — retrying in {}ms...",
                            pump_serial,
                            err_code,
                            err_msg,
                            backoff.as_millis()
                        ),
                    );
                })
                .is_some();
            if !announced {
                return;
            }

            let wait_ms = backoff.as_millis() as u64;
            let mut slept = 0u64;
            while slept < wait_ms {
                if hub.shutdown_flag.load(Ordering::SeqCst)
                    || !pump_still_current(hub, pump_serial, pump_session_epoch, my_pump_epoch)
                {
                    return;
                }
                let step = (wait_ms - slept).min(50);
                thread::sleep(Duration::from_millis(step));
                slept += step;
            }

            if hub.shutdown_flag.load(Ordering::SeqCst)
                || !pump_still_current(hub, pump_serial, pump_session_epoch, my_pump_epoch)
            {
                return;
            }
            if let Some(owner) = hub.competing_discovery_owner(pump_serial) {
                commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
                    hub.set_conn_state("connected");
                    hub.pause_for_competing_owner(pump_serial, &owner);
                });
                return;
            }
            if !hub.has_visible_clients() {
                commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
                    hub.set_conn_state("connected");
                });
                return;
            }

            // Do NOT invalidate caches unless daemon connect/ping actually fails!
            let daemon_ok = DaemonClient::connect_or_spawn(Some(pump_serial), hub.privilege)
                .and_then(|mut c| c.ping())
                .is_ok();
            if !daemon_ok {
                // X-BUG-P1-13: fence `invalidate_device_caches_for_port` under `(serial, session_epoch, pump_epoch)`
                // so a stale recovery thread NEVER deletes a newer session's forward or token!
                let invalidated = commit_if_pump_current(
                    hub,
                    pump_serial,
                    pump_session_epoch,
                    my_pump_epoch,
                    || {
                        hub.push_log(
                            "warn",
                            format!(
                                "Daemon ping failed for {} during stream recovery — resetting stale caches & reconnecting...",
                                pump_serial
                            ),
                        );
                        invalidate_device_caches_for_port(
                            pump_serial,
                            (pump_video_port > 0).then_some(pump_video_port),
                        );
                        *hub.caches_invalidated_serial.lock().unwrap() =
                            Some(pump_serial.to_string());
                    },
                )
                .is_some();
                if !invalidated {
                    return;
                }
                if DaemonClient::connect_or_spawn(Some(pump_serial), hub.privilege)
                    .and_then(|mut c| c.ping())
                    .is_err()
                {
                    hub.enter_waiting_for_device(
                        pump_serial,
                        pump_session_epoch,
                        "offline",
                        "Daemon unreachable after stream drop",
                    );
                    return;
                }
                commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
                    *hub.caches_invalidated_serial.lock().unwrap() = None;
                });
            }

            let fwd_port = match ensure_video_forward_port(pump_serial) {
                Ok(p) => p,
                Err(e) => {
                    hub.enter_waiting_for_device(pump_serial, pump_session_epoch, "offline", &e);
                    return;
                }
            };

            if let Some(owner) = hub.competing_discovery_owner(pump_serial) {
                commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
                    hub.set_conn_state("connected");
                    hub.pause_for_competing_owner(pump_serial, &owner);
                });
                return;
            }

            let committed =
                commit_if_pump_current(hub, pump_serial, pump_session_epoch, my_pump_epoch, || {
                    *hub.video_fwd_port.lock().unwrap() = fwd_port;
                    hub.set_conn_state("connected");
                    hub.broadcast_text(
                        &json!({
                            "type": "connection_state",
                            "state": "connected",
                            "serial": pump_serial,
                            "sessionEpoch": pump_session_epoch,
                            "message": ""
                        })
                        .to_string(),
                    );
                })
                .is_some();
            if committed {
                hub.restart_video_pump_if_visible();
            }
        }
    }
}

fn connect_upstream_video_socket(
    hub: &LiveHub,
    serial: &str,
    session_epoch: u64,
) -> Result<(TcpStream, u16), String> {
    let cached_port = *hub.video_fwd_port.lock().unwrap();
    if cached_port > 0
        && let Ok(sock) = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], cached_port)),
            Duration::from_millis(2000),
        )
    {
        return Ok((sock, cached_port));
    }
    let fresh_port = ensure_video_forward_port(serial)?;
    // Never publish a stale pump's forward into a newer session (`P1-12`)
    if !commit_if_session_current(hub, serial, session_epoch, || {
        *hub.video_fwd_port.lock().unwrap() = fresh_port;
    }) {
        return Err("Session changed while re-establishing video forward".into());
    }
    let sock = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], fresh_port)),
        Duration::from_millis(2000),
    )
    .map_err(|e| format!("Video stream connect failed on :{}: {}", fresh_port, e))?;
    Ok((sock, fresh_port))
}

fn is_read_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn run_shared_video_pump_inner(
    hub: &LiveHub,
    my_epoch: u64,
) -> (String, u64, u16, Option<(String, String)>) {
    hub.stream_health.lock().unwrap().on_pump_started();
    let snap = hub.session_snapshot();
    let pump_serial = snap.serial;
    let pump_session_epoch = snap.epoch;
    let (mut video_sock, pump_video_port) =
        match connect_upstream_video_socket(hub, &pump_serial, pump_session_epoch) {
            Ok(pair) => pair,
            Err(e) => {
                let port_hint = *hub.video_fwd_port.lock().unwrap();
                return (
                    pump_serial,
                    pump_session_epoch,
                    port_hint,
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

    // Publish a SHUTDOWN-ONLY handle immediately (so stop/switch can interrupt auth/greeting), but
    // NOT the control writer: no viewer IDR byte may precede the auth line (`P1-14`).
    let Ok(writer_clone) = video_sock.try_clone() else {
        return (
            pump_serial,
            pump_session_epoch,
            pump_video_port,
            Some((
                "CONNECT_FAILED".into(),
                "Failed cloning upstream video socket".into(),
            )),
        );
    };
    {
        let mut st = hub.stream.lock().unwrap();
        if st.pump_epoch != my_epoch || st.paused_for_visibility || st.visible_client_count() == 0 {
            let _ = video_sock.shutdown(Shutdown::Both);
            return (pump_serial, pump_session_epoch, pump_video_port, None);
        }
        st.upstream_conn = video_sock.try_clone().ok();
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
            pump_video_port,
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
                pump_video_port,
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
                pump_video_port,
                Some((
                    "VIDEO_HEADER_ERROR".into(),
                    format!("Failed reading video header: {}", e),
                )),
            );
        }
        Ok(_) => {}
    }

    // After the greeting keep a bounded liveness deadline: `ScreenStreamer` sends PKT_HEARTBEAT
    // every ~4s even on static/sleeping screens, so 15s of silence means a wedged encoder (`P1-16`).
    let _ = vid_reader
        .get_ref()
        .set_read_timeout(Some(UPSTREAM_LIVENESS_TIMEOUT));

    let Ok(mut hdr_v) = serde_json::from_str::<Value>(hdr_line.trim()) else {
        return (
            pump_serial,
            pump_session_epoch,
            pump_video_port,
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
            pump_video_port,
            Some((err_code.to_string(), msg)),
        );
    }

    // X-BUG-P1-09: parse monotonic `streamGen` from Line-1 video greeting JSON (`[CONTRACT-X74]`)
    let upstream_stream_gen = hdr_v
        .get("streamGen")
        .and_then(|n| n.as_u64())
        .filter(|&g| g > 0);

    let mut cur_gen = extract_stream_gen(&hdr_v, 1);
    if !apply_stream_metadata(
        hub,
        &mut hdr_v,
        "stream_init",
        cur_gen,
        &pump_serial,
        pump_session_epoch,
    ) {
        return (pump_serial, pump_session_epoch, pump_video_port, None);
    }
    let init_str = hdr_v.to_string();
    let deferred_hide_sock: Option<TcpStream> = {
        let mut st = hub.stream.lock().unwrap();
        if st.pump_epoch != my_epoch {
            return (pump_serial, pump_session_epoch, pump_video_port, None);
        }
        // X-BUG-P1-09: if viewer hid while handshake was in progress, write `'P'` + half-close
        // right now instead of abruptly disconnecting and waking the OLED panel!
        if st.pending_hide || st.paused_for_visibility {
            st.pending_hide = false;
            st.pending_idr = false;
            let _ = st.upstream_conn.take();
            let mut w = writer_clone;
            let _ = w.write_all(b"P").and_then(|_| w.flush());
            let _ = w.shutdown(Shutdown::Write);
            Some(w)
        } else {
            // Auth line written AND greeting received: NOW publish the control writer and flush any
            // IDR request queued by viewers that joined during the handshake (`P1-14`).
            st.upstream_stream_gen = upstream_stream_gen;
            st.upstream_writer = Some(writer_clone);
            if st.pending_idr {
                st.send_idr_request();
            }
            st.latest_stream_init = Some((cur_gen, init_str.clone()));
            st.latest_gop.clear();
            st.latest_gop_bytes = 0;
            st.gop_complete = false;
            let frame = encode_ws_frame(0x81, init_str.as_bytes());
            for c in &st.clients {
                c.push_stream_config(cur_gen, frame.clone());
            }
            None
        }
    };
    if let Some(sock) = deferred_hide_sock {
        if hub.screen_power_off.load(Ordering::SeqCst)
            && let Some(sg) = upstream_stream_gen
            && let Ok(mut c) = DaemonClient::connect_or_spawn(Some(&pump_serial), hub.privilege)
        {
            let _ = c.request_with_timeout(&format!("stream_pause\t{}", sg), 500);
        }
        drain_socket_fin(sock, Duration::from_millis(500));
        return (pump_serial, pump_session_epoch, pump_video_port, None);
    }

    let mut chunk_hdr = [0u8; 5];
    let mut payload_buf: Vec<u8> = Vec::with_capacity(128 * 1024);

    let read_failure = |hub: &LiveHub, e: &std::io::Error, what: &str| {
        let st = hub.stream.lock().unwrap();
        if st.pump_epoch != my_epoch || st.paused_for_visibility || st.visible_client_count() == 0 {
            return None;
        }
        if is_read_timeout(e) {
            Some((
                "VIDEO_STALL".to_string(),
                format!(
                    "No video data or heartbeat for {}s ({}) — recovering stalled encoder",
                    UPSTREAM_LIVENESS_TIMEOUT.as_secs(),
                    what
                ),
            ))
        } else {
            Some(("VIDEO_EOF".to_string(), format!("{}: {}", what, e)))
        }
    };

    loop {
        if hub.shutdown_flag.load(Ordering::SeqCst) {
            return (pump_serial, pump_session_epoch, pump_video_port, None);
        }
        {
            let st = hub.stream.lock().unwrap();
            if st.pump_epoch != my_epoch || st.paused_for_visibility {
                return (pump_serial, pump_session_epoch, pump_video_port, None);
            }
            // Note: when clients == 0 during browser 4s reload grace (`paused_for_visibility == false`),
            // keep the pump draining silently so `F5` reconnects without flashing OLED or restarting encoder!
            if !st.clients.is_empty() && st.visible_client_count() == 0 {
                return (pump_serial, pump_session_epoch, pump_video_port, None);
            }
        }
        if let Err(e) = vid_reader.read_exact(&mut chunk_hdr) {
            let reason = read_failure(hub, &e, "Video stream closed");
            return (pump_serial, pump_session_epoch, pump_video_port, reason);
        }
        let pkt_type = chunk_hdr[0];
        let payload_len =
            u32::from_be_bytes([chunk_hdr[1], chunk_hdr[2], chunk_hdr[3], chunk_hdr[4]]) as usize;
        if payload_len == 0 || payload_len > 8 * 1024 * 1024 {
            return (
                pump_serial,
                pump_session_epoch,
                pump_video_port,
                Some((
                    "INVALID_FRAME_LEN".into(),
                    format!("Invalid video packet length {}", payload_len),
                )),
            );
        }
        payload_buf.resize(payload_len, 0);
        if let Err(e) = vid_reader.read_exact(&mut payload_buf) {
            let reason = read_failure(hub, &e, "Video frame truncated");
            return (pump_serial, pump_session_epoch, pump_video_port, reason);
        }

        match pkt_type {
            // 0 = Delta H.264, 1 = Keyframe H.264 (Android payload = [pts_us: u64 BE, annex_b...])
            // WS binary wire format: [type: u8 (0|1), gen: u16 BE (2 bytes), pts_us: u64 BE (8 bytes), annex_b...]
            0 | 1 => {
                hub.stream_health
                    .lock()
                    .unwrap()
                    .on_frame_received(Instant::now());
                let is_key = pkt_type == 1;
                // X-P2-17: enforce 4 MiB single-frame cap (including keyframes) & 4 MiB GOP total budget!
                if payload_len > MAX_VIDEO_FRAME_BYTES {
                    let mut st = hub.stream.lock().unwrap();
                    if st.pump_epoch != my_epoch {
                        return (pump_serial, pump_session_epoch, pump_video_port, None);
                    }
                    st.latest_gop.clear();
                    st.latest_gop_bytes = 0;
                    st.gop_complete = false;
                    st.send_idr_request();
                    continue;
                }
                let ws_bin = Arc::new(encode_ws_video_frame(pkt_type, cur_gen, &payload_buf));
                let frame_len = ws_bin.len();
                let mut st = hub.stream.lock().unwrap();
                if st.pump_epoch != my_epoch {
                    return (pump_serial, pump_session_epoch, pump_video_port, None);
                }
                if is_key {
                    st.latest_gop.clear();
                    st.latest_gop_bytes = 0;
                    if frame_len <= MAX_CACHED_GOP_BYTES {
                        st.latest_gop.push_back((true, Arc::clone(&ws_bin)));
                        st.latest_gop_bytes = frame_len;
                        st.gop_complete = true;
                    } else {
                        st.gop_complete = false;
                    }
                } else if st.gop_complete {
                    if st.latest_gop.len() < MAX_CACHED_GOP_FRAMES
                        && st.latest_gop_bytes + frame_len <= MAX_CACHED_GOP_BYTES
                    {
                        st.latest_gop.push_back((false, Arc::clone(&ws_bin)));
                        st.latest_gop_bytes += frame_len;
                    } else {
                        st.gop_complete = false;
                        st.latest_gop.clear();
                        st.latest_gop_bytes = 0;
                    }
                }
                // Any viewer queue overflow = GOP discontinuity -> request a fresh IDR (`P1-15`)
                let mut needs_idr = false;
                for c in &st.clients {
                    if c.push_video(cur_gen, is_key, &ws_bin) {
                        needs_idr = true;
                    }
                }
                if needs_idr {
                    st.send_idr_request();
                }
            }
            // 2 = In-band stream_config JSON (exact codec tag after greeting, orientation, display, or quality change!)
            2 => {
                if let Ok(mut cfg_v) = serde_json::from_slice::<Value>(&payload_buf) {
                    cur_gen = next_reconfig_gen(cur_gen, &cfg_v);
                    if !apply_stream_metadata(
                        hub,
                        &mut cfg_v,
                        "stream_config",
                        cur_gen,
                        &pump_serial,
                        pump_session_epoch,
                    ) {
                        // Stale pump: never touch a newer session's geometry/prefs (`P1-12`)
                        return (pump_serial, pump_session_epoch, pump_video_port, None);
                    }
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
                        commit_if_session_current(hub, &pump_serial, pump_session_epoch, || {
                            let mut prefs = hub.prefs.lock().unwrap();
                            prefs.max_edge = m;
                            prefs.bitrate = b;
                            prefs.fps = f;
                            prefs.quality_preset = classify_quality_preset(m, b, f);
                        });
                    }
                    let cfg_str = cfg_v.to_string();
                    let mut init_copy = cfg_v;
                    if let Some(obj) = init_copy.as_object_mut() {
                        obj.insert("type".into(), json!("stream_init"));
                    }
                    let mut st = hub.stream.lock().unwrap();
                    if st.pump_epoch != my_epoch {
                        return (pump_serial, pump_session_epoch, pump_video_port, None);
                    }
                    st.latest_stream_init = Some((cur_gen, init_copy.to_string()));
                    st.latest_gop.clear();
                    st.latest_gop_bytes = 0;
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
                    if !session_still_current(hub, &pump_serial, pump_session_epoch) {
                        return (pump_serial, pump_session_epoch, pump_video_port, None);
                    }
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
                                commit_if_session_current(
                                    hub,
                                    &pump_serial,
                                    pump_session_epoch,
                                    || {
                                        *hub.prefs.lock().unwrap() = merged;
                                    },
                                );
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
                    return (
                        pump_serial,
                        pump_session_epoch,
                        pump_video_port,
                        Some((err_code, err_msg)),
                    );
                }
            }
            // 4 = PKT_HEARTBEAT `[uptime_ms: u64 BE]`: encoder pipeline alive while idle (`P1-16`).
            // Receiving it already re-armed the 15s liveness read deadline; nothing to forward.
            PKT_HEARTBEAT => {}
            other => {
                return (
                    pump_serial,
                    pump_session_epoch,
                    pump_video_port,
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

fn next_reconfig_gen(cur_gen: u16, cfg_v: &Value) -> u16 {
    let advertised = extract_stream_gen(cfg_v, 0);
    if advertised > 0 && advertised != cur_gen {
        advertised
    } else {
        let bumped = cur_gen.wrapping_add(1);
        if bumped == 0 { 1 } else { bumped }
    }
}

/// Tags a pump metadata message with `(type, gen, sessionEpoch)` and applies its geometry ONLY if
/// the pump's session is still current (fenced under the transition lock, `P1-12`). Returns
/// `false` for a stale pump, which must then stop without touching shared state.
fn apply_stream_metadata(
    hub: &LiveHub,
    v: &mut Value,
    msg_type: &str,
    stream_gen: u16,
    pump_serial: &str,
    pump_session_epoch: u64,
) -> bool {
    if let Some(obj) = v.as_object_mut() {
        obj.insert("type".into(), json!(msg_type));
        obj.insert("gen".into(), json!(stream_gen));
        obj.insert("sessionEpoch".into(), json!(pump_session_epoch));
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
    commit_if_session_current(hub, pump_serial, pump_session_epoch, || {
        if phys_w > 0 && phys_h > 0 {
            hub.update_viewport_and_notify_overlay(phys_w, phys_h, rotation);
        }
    })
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
    write_http_response_with_headers(stream, status, content_type, body, &[])
}

fn write_http_response_with_headers(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        303 => "See Other",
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
    let mut extra = String::new();
    for (k, v) in extra_headers {
        // Header injection guard: never emit CR/LF from caller-supplied values
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            continue;
        }
        extra.push_str(k);
        extra.push_str(": ");
        extra.push_str(v);
        extra.push_str("\r\n");
    }
    let hdr = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n{}Connection: close\r\n\r\n",
        status,
        reason,
        content_type,
        body.len(),
        extra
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
    fn control_gate_reconciliation_preserves_user_takeover_across_dead_pid_and_handoff() {
        let user_dead = ControlState {
            mode: "user".into(),
            reason: "Human touch".into(),
            since_epoch_ms: 1000,
            owner_pid: 999999,
        };
        // Agent/crash close must NOT silently release a human takeover (`P0-07`)
        let (res1, changed1) = reconcile_gate_state_with(user_dead, |_| false);
        assert!(changed1);
        assert_eq!(res1.mode, "user");
        assert_eq!(res1.owner_pid, 0);
        assert_eq!(res1.since_epoch_ms, 1000);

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

    fn test_hub(serial: &str, hw_serial: &str) -> LiveHub {
        LiveHub {
            session: (
                Mutex::new(SessionState {
                    ident: ActiveSessionIdentity {
                        serial: serial.into(),
                        hw_serial: hw_serial.into(),
                        epoch: 1,
                        transitioning: false,
                    },
                    in_flight: 0,
                }),
                Condvar::new(),
            ),
            active_model: RwLock::new("Pixel_9".into()),
            active_rom: RwLock::new("AOSP".into()),
            active_android_version: RwLock::new("15".into()),
            conn_state: RwLock::new("connected".into()),
            screen_power_off: AtomicBool::new(false),
            device_interactive: AtomicBool::new(true),
            rotation_frozen: AtomicBool::new(false),
            conflict_reason: Mutex::new(None),
            active_touch_pointer: Mutex::new(None),
            logs: Mutex::new(VecDeque::new()),
            prefs: Mutex::new(UserPrefs::default()),
            device_switch_lock: Mutex::new(()),
            cleanup_state: (Mutex::new(CleanupPhase::Running), Condvar::new()),
            display_restored_on_shutdown: AtomicBool::new(true),
            deck_lock: Mutex::new(None),
            stream_health: Mutex::new(RapidEofTracker::new()),
            caches_invalidated_serial: Mutex::new(None),
            privilege: PrivilegeMode::Auto,
            port: 27980,
            auto_open_window: true,
            had_viewer: AtomicBool::new(false),
            viewer_grace_gen: AtomicU64::new(0),
            instance_id: "inst-test".into(),
            token: "tok-test".into(),
            boot_nonces: Mutex::new(HashMap::new()),
            deck_sessions: Mutex::new(VecDeque::new()),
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
            viewer_renderers: Mutex::new(HashMap::new()),
            overlay_proxy: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn device_switch_state_and_hotplug_wifi_recovery_target() {
        let hub = test_hub("USB12345", "HW-999");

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

        let epoch_before = hub.current_session_epoch();
        let (prev, new_epoch) = hub.commit_device_identity(
            &recovered.serial,
            &recovered.hw_serial,
            &recovered.model,
            "AOSP",
            &recovered.android_version,
        );
        assert_eq!(prev, "USB12345");
        assert!(new_epoch > epoch_before);
        assert_eq!(hub.active_serial(), "192.168.1.50:5555");
        assert_eq!(hub.active_hw_serial(), "HW-999");
        assert_eq!(hub.current_session_epoch(), new_epoch);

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
        let hw_same = format!("HW_SAME_{}", ts);
        let hw_diff = format!("HW_DIFF_{}", ts);

        let handoff = ControlState {
            mode: "handoff".into(),
            reason: "Solve CAPTCHA".into(),
            since_epoch_ms: ts,
            owner_pid: 0,
        };
        persist_control_gate_state(&usb_ser, "", &handoff).unwrap();
        assert!(control_gate_file(&usb_ser).exists());

        // Same physical hw_serial (USB -> Wi-Fi): handoff is keyed by physical `hw_serial` (`X-P0-04`)
        // so BOTH USB and Wi-Fi aliases see the active handoff lock!
        let migrated = migrate_or_reset_control_gate(
            &usb_ser,
            &hw_same,
            &wifi_ser,
            &hw_same,
            &handoff,
            std::process::id(),
        )
        .unwrap();
        assert_eq!(migrated.mode, "handoff");
        assert!(!control_gate_file(&usb_ser).exists());
        assert!(control_gate_hw_file(&hw_same).exists());
        // Cross-transport lookup on the OLD USB alias resolves the same physical `hw_serial` gate!
        assert_eq!(
            load_and_reconcile_persisted_gate_for(&usb_ser, &hw_same).mode,
            "handoff"
        );
        assert_eq!(
            load_and_reconcile_persisted_gate_for(&wifi_ser, &hw_same).mode,
            "handoff"
        );

        // Different physical hw_serial: user mode on old device is cleared to agent
        let user_ctrl = ControlState {
            mode: "user".into(),
            reason: "Manual tap".into(),
            since_epoch_ms: ts,
            owner_pid: std::process::id(),
        };
        persist_control_gate_state(&wifi_ser, &hw_same, &user_ctrl).unwrap();
        let switched = migrate_or_reset_control_gate(
            &wifi_ser,
            &hw_same,
            &other_ser,
            &hw_diff,
            &user_ctrl,
            std::process::id(),
        )
        .unwrap();
        assert_eq!(switched.mode, "agent");
        assert!(!control_gate_hw_file(&hw_same).exists());
        assert!(!control_gate_file(&wifi_ser).exists());
        let _ = fs::remove_file(control_gate_file(&usb_ser));
        let _ = fs::remove_file(control_gate_file(&wifi_ser));
        let _ = fs::remove_file(control_gate_file(&other_ser));
        let _ = fs::remove_file(control_gate_hw_file(&hw_same));
        let _ = fs::remove_file(control_gate_hw_file(&hw_diff));
    }

    #[test]
    fn deck_lock_guard_is_kernel_exclusive_per_physical_phone_across_transports() {
        let ts = now_epoch_ms();
        let usb = format!("TESTUSB{}", ts);
        let wifi = format!("10.9.8.7:{}", (ts % 40000) + 10000);
        let hw = format!("HWLOCK{}", ts);

        // 1. USB deck acquires the physical-identity lease (hw key + serial key)
        let guard_a = DeckLockGuard::acquire_for_device(&usb, &hw, "instA")
            .expect("first acquire must succeed");
        assert!(guard_a.covers_key(&format!("hw_{}", hw)));
        assert!(guard_a.covers_key(&format!("serial_{}", usb)));

        // 2. Concurrent Wi-Fi launch for the SAME phone is refused by the shared hw key (`P1-11`)
        let err = DeckLockGuard::acquire_for_device(&wifi, &hw, "instB")
            .expect_err("same phone over Wi-Fi must be blocked while USB deck holds the lease");
        assert!(matches!(err, DeckLockAcquireError::Contended { .. }));

        // 3. Same serial without hw identity is also refused (serial key)
        assert!(DeckLockGuard::acquire_for_device(&usb, "", "instC").is_err());

        // 4. Owner migrates USB -> Wi-Fi: extending keeps the hw lock and adds the Wi-Fi key
        let mut guard_a = guard_a;
        guard_a
            .extend_for_device(&wifi, &hw, "instA")
            .expect("owner may extend its own lease");
        assert!(guard_a.covers_key(&format!("serial_{}", wifi)));

        // 5. Releasing (or a crash closing the handles) frees every key — no unlink-reclaim race
        drop(guard_a);
        let guard_b = DeckLockGuard::acquire_for_device(&wifi, &hw, "instB")
            .expect("lease must be acquirable after the owner released it");
        drop(guard_b);
        for key in deck_lock_keys(&usb, &hw)
            .into_iter()
            .chain(deck_lock_keys(&wifi, &hw))
        {
            let _ = fs::remove_file(deck_lock_file(&key));
        }
        assert_eq!(deck_lock_contended_owner_pid("4242:inst"), Some(4242));
        assert_eq!(deck_lock_contended_owner_pid("garbage"), None);
    }

    #[test]
    fn sanitize_upload_filename_and_target_dir_resolution() {
        let ts = 1_733_550_000_000u64;

        // Path traversal & Windows paths stripped strictly to safe basename
        assert_eq!(sanitize_upload_filename("../../etc/passwd", ts), "passwd");
        assert_eq!(
            sanitize_upload_filename(r"C:\Users\Alice\My Photo (1).PNG", ts),
            "My_Photo_1.PNG"
        );
        assert_eq!(sanitize_upload_filename("-evil.jpg", ts), "evil.jpg");
        assert_eq!(
            sanitize_upload_filename("bad'name$cmd;x.pdf", ts),
            "bad_name_cmd_x.pdf"
        );
        assert_eq!(sanitize_upload_filename("foo..bar.txt", ts), "foo_bar.txt");

        // Non-ASCII stem preserves safe image extension
        assert_eq!(
            sanitize_upload_filename("截图.png", ts),
            format!("paste_{}.png", ts)
        );
        // Empty / dots-only fallback to paste_<ts>.bin
        assert_eq!(
            sanitize_upload_filename("", ts),
            format!("paste_{}.bin", ts)
        );
        assert_eq!(
            sanitize_upload_filename("...", ts),
            format!("paste_{}.bin", ts)
        );
        assert_eq!(
            sanitize_upload_filename("///", ts),
            format!("paste_{}.bin", ts)
        );

        // Long filename capped while preserving extension
        let long_name = format!("{}.webp", "a".repeat(200));
        let clean_long = sanitize_upload_filename(&long_name, ts);
        assert!(clean_long.ends_with(".webp"));
        assert!(clean_long.len() <= 105);

        // Target dir routing for auto / pictures / download
        assert_eq!(
            resolve_upload_target_dir("auto", "shot.PNG").unwrap(),
            "/sdcard/Pictures/DroidDOM"
        );
        assert_eq!(
            resolve_upload_target_dir("auto", "pic.jpeg").unwrap(),
            "/sdcard/Pictures/DroidDOM"
        );
        assert_eq!(
            resolve_upload_target_dir("auto", "img.bmp").unwrap(),
            "/sdcard/Pictures/DroidDOM"
        );
        assert_eq!(
            resolve_upload_target_dir("auto", "report.pdf").unwrap(),
            "/sdcard/Download/DroidDOM"
        );
        assert_eq!(
            resolve_upload_target_dir("pictures", "notes.txt").unwrap(),
            "/sdcard/Pictures/DroidDOM"
        );
        assert_eq!(
            resolve_upload_target_dir("download", "shot.png").unwrap(),
            "/sdcard/Download/DroidDOM"
        );
        assert!(resolve_upload_target_dir("../system", "x.bin").is_err());
    }

    #[test]
    fn rapid_eof_tracker_backoff_healthy_reset_and_circuit_breaker() {
        let mut tracker = RapidEofTracker::new();
        let t0 = Instant::now();

        // 1st and 2nd rapid drops while device stays online -> 450ms, then 1200ms backoff
        assert_eq!(
            tracker.record_online_drop(t0),
            RapidEofDecision::RetryAfter(Duration::from_millis(450))
        );
        assert_eq!(
            tracker.record_online_drop(t0 + Duration::from_secs(1)),
            RapidEofDecision::RetryAfter(Duration::from_millis(1200))
        );
        assert!(!tracker.is_conflict_paused());

        // 3rd rapid drop within 10s -> trips circuit breaker cleanly!
        assert_eq!(
            tracker.record_online_drop(t0 + Duration::from_secs(3)),
            RapidEofDecision::CircuitBreak
        );
        assert!(tracker.is_conflict_paused());

        // Manual Reconnect resets conflict latch & drop counter
        tracker.reset_for_manual_retry();
        assert!(!tracker.is_conflict_paused());
        assert_eq!(
            tracker.record_online_drop(t0 + Duration::from_secs(4)),
            RapidEofDecision::RetryAfter(Duration::from_millis(450))
        );
        assert_eq!(
            tracker.record_online_drop(t0 + Duration::from_secs(5)),
            RapidEofDecision::RetryAfter(Duration::from_millis(1200))
        );

        // Stream connects, receives frames, and stays healthy >= 5s -> resets rapid_eof_count = 0!
        tracker.on_pump_started();
        tracker.on_frame_received(t0 + Duration::from_secs(6));
        tracker.on_frame_received(t0 + Duration::from_secs(11));
        assert_eq!(tracker.rapid_eof_count, 0);
        assert!(tracker.last_stream_healthy_at.is_some());
        assert_eq!(
            tracker.record_online_drop(t0 + Duration::from_secs(12)),
            RapidEofDecision::RetryAfter(Duration::from_millis(450))
        );

        // Drops separated by >10s also reset the rapid-drop window
        assert_eq!(
            tracker.record_online_drop(t0 + Duration::from_secs(25)),
            RapidEofDecision::RetryAfter(Duration::from_millis(450))
        );

        // Static screen staying connected >=5s after 1 keyframe resets rapid_eof_count on later drop
        tracker.on_pump_started();
        tracker.on_frame_received(t0 + Duration::from_secs(26));
        assert_eq!(
            tracker.record_online_drop(t0 + Duration::from_secs(32)),
            RapidEofDecision::RetryAfter(Duration::from_millis(450))
        );
    }

    #[test]
    fn windows_app_browser_candidates_include_edge_and_chrome_paths() {
        let local = std::ffi::OsStr::new(r"C:\Users\Alice\AppData\Local");
        let with_local = windows_app_browser_candidates(Some(local));
        assert_eq!(with_local.len(), 5);
        assert_eq!(
            with_local[0],
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe")
        );
        assert_eq!(
            with_local[1],
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe")
        );
        assert_eq!(
            with_local[2],
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe")
        );
        assert_eq!(
            with_local[3],
            PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe")
        );
        assert_eq!(
            with_local[4],
            PathBuf::from(local)
                .join("Google")
                .join("Chrome")
                .join("Application")
                .join("chrome.exe")
        );

        let without_local = windows_app_browser_candidates(None);
        assert_eq!(without_local.len(), 4);
    }

    #[test]
    fn followup_type2_reconfig_advances_gen_and_supersedes_greeting() {
        // Explicit bumped gen from ScreenStreamer is preserved
        assert_eq!(
            next_reconfig_gen(1, &json!({ "gen": 2, "codec": "avc1.64001f" })),
            2
        );
        // Same-gen follow-up codec update or missing gen still strictly advances generation
        assert_eq!(
            next_reconfig_gen(1, &json!({ "gen": 1, "codec": "avc1.64001f" })),
            2
        );
        assert_eq!(next_reconfig_gen(1, &json!({ "codec": "avc1.42e01e" })), 2);
        // Wraparound never produces gen=0
        assert_eq!(next_reconfig_gen(u16::MAX, &json!({ "gen": u16::MAX })), 1);

        // Queued placeholder greeting is superseded cleanly while control messages stay intact
        let mut q = ClientQueue::new();
        let ctrl = encode_ws_frame(0x81, br#"{"type":"device_info"}"#);
        let greeting = encode_ws_frame(
            0x81,
            br#"{"type":"stream_init","gen":1,"codec":"avc1.640028"}"#,
        );
        let real_cfg = encode_ws_frame(
            0x81,
            br#"{"type":"stream_config","gen":2,"codec":"avc1.64001f"}"#,
        );
        let stale_gen1 = Arc::new(encode_ws_video_frame(1, 1, &[0x11]));
        let fresh_gen2 = Arc::new(encode_ws_video_frame(1, 2, &[0x22]));

        q.push_control(ctrl.clone());
        q.push_stream_config(1, greeting);
        q.push_stream_config(2, real_cfg.clone());
        // Stale gen-1 video arriving after gen-2 barrier is dropped; gen-2 keyframe passes through
        q.push_video(1, true, &stale_gen1);
        assert_eq!(q.video_count, 0);
        q.push_video(2, true, &fresh_gen2);
        assert_eq!(q.video_count, 1);

        assert_eq!(q.pop_next().unwrap(), ctrl);
        assert_eq!(q.pop_next().unwrap(), real_cfg);
        assert_eq!(q.pop_next().unwrap(), *fresh_gen2);
        assert!(q.pop_next().is_none());
    }

    #[test]
    fn session_epoch_enforcement_rejects_missing_malformed_stale_and_transitioning() {
        let ident = ActiveSessionIdentity {
            serial: "PHONE_A".into(),
            hw_serial: "HW-A".into(),
            epoch: 7,
            transitioning: false,
        };
        // Missing / null epochs are rejected with 400 (never silently accepted)
        assert_eq!(
            validate_session_request(&ident, None, None),
            Err(SessionLeaseError::Missing)
        );
        assert_eq!(
            validate_session_request(&ident, Some(&Value::Null), None),
            Err(SessionLeaseError::Missing)
        );
        // Non-integer epochs are malformed (400)
        for bad in [json!("7"), json!(7.5), json!(-1), json!(true), json!([7])] {
            assert_eq!(
                validate_session_request(&ident, Some(&bad), None),
                Err(SessionLeaseError::Malformed),
                "{:?} must be malformed",
                bad
            );
        }
        assert_eq!(SessionLeaseError::Missing.status_and_body().0, 400);
        assert_eq!(
            SessionLeaseError::Malformed.status_and_body().1["code"],
            json!("MISSING_SESSION_EPOCH")
        );
        // Mismatched epoch -> 409 STALE_SESSION carrying the authoritative epoch + serial
        let stale = validate_session_request(&ident, Some(&json!(6)), None).unwrap_err();
        let (status, body) = stale.status_and_body();
        assert_eq!(status, 409);
        assert_eq!(body["code"], json!("STALE_SESSION"));
        assert_eq!(body["sessionEpoch"], json!(7));
        assert_eq!(body["activeSerial"], json!("PHONE_A"));
        // Right epoch but captured for another phone -> stale too
        assert!(matches!(
            validate_session_request(&ident, Some(&json!(7)), Some("PHONE_B")),
            Err(SessionLeaseError::Stale { .. })
        ));
        assert_eq!(
            validate_session_request(&ident, Some(&json!(7)), Some("PHONE_A")),
            Ok(())
        );
        assert_eq!(
            validate_session_request(&ident, Some(&json!(7)), Some("")),
            Ok(())
        );
        // Mid-switch: every device-scoped request is refused with 409
        let mut switching = ident.clone();
        switching.transitioning = true;
        let err = validate_session_request(&switching, Some(&json!(7)), None).unwrap_err();
        assert!(matches!(err, SessionLeaseError::Transitioning { .. }));
        assert_eq!(err.status_and_body().0, 409);

        // Query-string epochs
        assert_eq!(
            query_session_epoch_value("/api/clipboard?sessionEpoch=12&expectedSerial=X"),
            Some(json!(12))
        );
        assert_eq!(
            query_session_epoch_value("/api/clipboard?sessionEpoch=abc"),
            Some(json!("abc"))
        );
        assert_eq!(query_session_epoch_value("/api/clipboard"), None);
    }

    #[test]
    fn session_lease_blocks_switch_commit_and_identity_publishes_atomically() {
        let hub = Arc::new(test_hub("PHONE_A", "HW-A"));
        let lease = hub
            .acquire_session_lease(Some(&json!(1)), Some("PHONE_A"))
            .expect("current epoch must lease");
        assert_eq!(lease.serial, "PHONE_A");

        // A switch committing Phone B must wait for the in-flight lease to drain
        let committed = Arc::new(AtomicBool::new(false));
        let (h2, c2) = (Arc::clone(&hub), Arc::clone(&committed));
        let switcher = thread::spawn(move || {
            h2.begin_session_transition();
            c2.store(true, Ordering::SeqCst);
            h2.commit_device_identity("PHONE_B", "HW-B", "Pixel", "AOSP", "16")
        });
        thread::sleep(Duration::from_millis(120));
        assert!(
            !committed.load(Ordering::SeqCst),
            "switch must not begin while a device lease is held"
        );
        drop(lease);
        let (old, new_epoch) = switcher.join().unwrap();
        assert!(committed.load(Ordering::SeqCst));
        assert_eq!(old, "PHONE_A");
        assert_eq!(new_epoch, 3);

        // Old epoch / old serial requests are now stale; the new snapshot is coherent
        assert!(matches!(
            hub.acquire_session_lease(Some(&json!(1)), None),
            Err(SessionLeaseError::Stale { .. })
        ));
        let lease_b = hub
            .acquire_session_lease(Some(&json!(new_epoch)), Some("PHONE_B"))
            .unwrap();
        assert_eq!(
            (lease_b.serial.as_str(), lease_b.hw_serial.as_str()),
            ("PHONE_B", "HW-B")
        );
        drop(lease_b);

        // Aborted transition keeps the device but fences everything issued during it
        let mid = hub.begin_session_transition();
        assert!(matches!(
            hub.acquire_session_lease(Some(&json!(mid)), None),
            Err(SessionLeaseError::Transitioning { .. })
        ));
        let reverted = hub.abort_session_transition();
        assert!(reverted > mid);
        assert_eq!(hub.active_serial(), "PHONE_B");
        assert!(
            hub.acquire_session_lease(Some(&json!(reverted)), None)
                .is_ok()
        );
    }

    #[test]
    fn bootstrap_nonce_is_single_use_expiring_and_exchanged_for_session_cookie() {
        let now = Instant::now();
        let mut nonces: HashMap<String, Instant> = HashMap::new();
        let mut sessions: VecDeque<String> = VecDeque::new();
        let good = generate_random_hex_128();
        let expired = generate_random_hex_128();
        nonces.insert(good.clone(), now + Duration::from_secs(60));
        nonces.insert(expired.clone(), now - Duration::from_millis(1));

        // Malformed / unknown nonces never mint a session
        assert!(redeem_boot_nonce_in(&mut nonces, &mut sessions, "not-hex", None, now).is_none());
        assert!(
            redeem_boot_nonce_in(
                &mut nonces,
                &mut sessions,
                &generate_random_hex_128(),
                None,
                now
            )
            .is_none()
        );
        // Expired nonce is consumed without a session
        assert!(redeem_boot_nonce_in(&mut nonces, &mut sessions, &expired, None, now).is_none());
        assert!(!nonces.contains_key(&expired));
        // Valid nonce -> fresh 128-bit session id, exactly once
        let sid = redeem_boot_nonce_in(&mut nonces, &mut sessions, &good, None, now).unwrap();
        assert!(is_hex_token_128(&sid));
        assert_ne!(sid, good);
        assert!(sessions.iter().any(|s| s == &sid));
        assert!(redeem_boot_nonce_in(&mut nonces, &mut sessions, &good, None, now).is_none());

        // Re-bootstrap with an already-valid cookie reuses the session and bumps it to MRU (`X-P2-18`)
        let reuse_nonce = generate_random_hex_128();
        nonces.insert(reuse_nonce.clone(), now + Duration::from_secs(60));
        let reused =
            redeem_boot_nonce_in(&mut nonces, &mut sessions, &reuse_nonce, Some(&sid), now)
                .unwrap();
        assert_eq!(reused, sid);

        // Session cap evicts LRU (oldest) sessions instead of random HashSet victim (`X-P2-18`)
        for _ in 0..(MAX_DECK_SESSIONS + 5) {
            let n = generate_random_hex_128();
            nonces.insert(n.clone(), now + Duration::from_secs(60));
            assert!(redeem_boot_nonce_in(&mut nonces, &mut sessions, &n, None, now).is_some());
        }
        assert!(sessions.len() <= MAX_DECK_SESSIONS);

        // Port-scoped cookie isolation (`X-BUG-P1-06`): two decks on different ports never collide
        let cname_a = session_cookie_name(27980);
        let cname_b = session_cookie_name(27981);
        assert_eq!(cname_a, "droiddom_sid_27980");
        assert_eq!(cname_b, "droiddom_sid_27981");
        assert_ne!(cname_a, cname_b);
        let sid_b = generate_random_hex_128();
        let hdr = format!(
            "theme=dark; {}={}; {}={}; other=1",
            cname_a, sid, cname_b, sid_b
        );
        assert_eq!(extract_cookie(Some(&hdr), &cname_a), Some(sid.clone()));
        assert_eq!(extract_cookie(Some(&hdr), &cname_b), Some(sid_b));
        assert_eq!(extract_cookie(Some("theme=dark"), &cname_a), None);
        assert_eq!(extract_cookie(None, &cname_a), None);

        // Hub-level mint -> redeem -> cookie validation; the bootstrap URL never carries the token
        let hub = test_hub("PHONE_A", "");
        let url = hub.mint_boot_url();
        assert!(url.starts_with("http://127.0.0.1:27980/?boot="));
        assert!(!url.contains(&hub.token));
        let nonce = extract_query_param(&url["http://127.0.0.1:27980".len()..], "boot").unwrap();
        let sid = hub
            .redeem_boot_nonce(&nonce, None)
            .expect("fresh nonce redeems");
        assert!(hub.is_valid_deck_session(&sid));
        assert!(
            hub.redeem_boot_nonce(&nonce, None).is_none(),
            "nonce is single-use"
        );
        assert!(!hub.is_valid_deck_session(&generate_random_hex_128()));
        // Forbidden page must not leak the bootstrap token
        let forbidden = String::from_utf8_lossy(DECK_FORBIDDEN_HTML);
        assert!(!forbidden.contains("__DROIDDOM_TOKEN"));
        assert!(forbidden.contains("403"));
    }

    #[test]
    fn upload_naming_derives_extension_from_mime_and_dedupes_collisions() {
        assert_eq!(extension_for_mime("image/jpeg"), Some("jpg"));
        assert_eq!(extension_for_mime("image/webp"), Some("webp"));
        assert_eq!(extension_for_mime("IMAGE/PNG; charset=binary"), Some("png"));
        assert_eq!(extension_for_mime("application/x-unknown"), None);

        // Missing extension / `.bin` placeholder takes the MIME extension
        assert_eq!(
            apply_mime_extension("paste_1", Some("image/jpeg")),
            "paste_1.jpg"
        );
        assert_eq!(
            apply_mime_extension("paste_1.bin", Some("image/webp")),
            "paste_1.webp"
        );
        // Equivalent extension is kept; contradicting image extension is corrected
        assert_eq!(
            apply_mime_extension("photo.jpeg", Some("image/jpeg")),
            "photo.jpeg"
        );
        assert_eq!(
            apply_mime_extension("photo.png", Some("image/jpeg")),
            "photo.jpg"
        );
        assert_eq!(
            apply_mime_extension("notes.txt", Some("image/png")),
            "notes.png"
        );
        // Unknown MIME or no MIME leaves the sanitized name untouched
        assert_eq!(apply_mime_extension("report.pdf", None), "report.pdf");
        assert_eq!(
            apply_mime_extension("data.csv", Some("application/x-foo")),
            "data.csv"
        );
        // MIME-derived image names route to Pictures
        assert_eq!(
            resolve_upload_target_dir("auto", &apply_mime_extension("clip", Some("image/webp")))
                .unwrap(),
            "/sdcard/Pictures/DroidDOM"
        );

        let mut existing: HashSet<String> = HashSet::new();
        assert_eq!(dedupe_upload_name("name.png", &existing), "name.png");
        existing.insert("name.png".into());
        assert_eq!(dedupe_upload_name("name.png", &existing), "name_1.png");
        existing.insert("name_1.png".into());
        assert_eq!(dedupe_upload_name("name.png", &existing), "name_2.png");
        existing.insert("README".into());
        assert_eq!(dedupe_upload_name("README", &existing), "README_1");
    }

    #[test]
    fn client_queue_byte_budget_marks_gop_discontinuous_and_requests_idr_once() {
        let mut q = ClientQueue::new();
        let key = Arc::new(vec![1u8; 1024]);
        let big_delta = Arc::new(vec![0u8; CLIENT_VIDEO_QUEUE_MAX_BYTES / 2]);
        assert!(!q.push_video(1, true, &key));
        assert!(!q.push_video(1, false, &big_delta));
        // Second big delta would exceed 4 MiB: discontinuity -> IDR requested exactly once
        assert!(q.push_video(1, false, &big_delta));
        assert!(q.awaiting_keyframe);
        assert!(q.video_bytes <= CLIENT_VIDEO_QUEUE_MAX_BYTES);
        // Further deltas are discarded silently until an intact keyframe arrives
        assert!(!q.push_video(1, false, &Arc::new(vec![0u8; 16])));
        assert!(!q.push_video(1, true, &key));
        assert!(!q.awaiting_keyframe);
        let queued_bytes: usize = q
            .items
            .iter()
            .map(|it| match it {
                ClientQueueItem::Video { frame, .. } => frame.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(queued_bytes, q.video_bytes);

        // Frame-count overflow behaves the same way
        let mut q2 = ClientQueue::new();
        let small = Arc::new(vec![0u8; 8]);
        assert!(!q2.push_video(1, true, &small));
        let mut idr_requests = 0;
        for _ in 0..(CLIENT_VIDEO_QUEUE_CAP * 2) {
            if q2.push_video(1, false, &small) {
                idr_requests += 1;
            }
        }
        assert_eq!(idr_requests, 1);
    }

    #[test]
    fn idr_requests_queue_until_authenticated_writer_and_pump_admission_respects_breaker() {
        let mut st = StreamCoordinator::new();
        // No authenticated writer yet: request is queued, never written ahead of `auth`
        st.send_idr_request();
        assert!(st.pending_idr);
        st.stop_upstream_socket();
        assert!(!st.pending_idr);

        let hub = test_hub("PHONE_A", "");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_sock = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server_sock, _) = listener.accept().unwrap();
        let viewer = Arc::new(WsClientHandle {
            id: 1,
            queue: Mutex::new(ClientQueue::new()),
            cv: Condvar::new(),
            stream_shutdown: client_sock,
        });

        let mut guard = hub.stream.lock().unwrap();
        // No visible viewers -> no pump
        assert_eq!(hub.maybe_start_video_pump_locked(&mut guard, false), None);
        guard.clients.push(Arc::clone(&viewer));
        // Tripped rapid-EOF / competing-owner breaker blocks EVERY pump start (`P1-17`)
        assert_eq!(hub.maybe_start_video_pump_locked(&mut guard, true), None);
        assert!(!guard.pump_running);
        // Healthy: exactly one pump is admitted
        let epoch = hub.maybe_start_video_pump_locked(&mut guard, false);
        assert!(epoch.is_some());
        assert!(guard.pump_running);
        assert_eq!(hub.maybe_start_video_pump_locked(&mut guard, false), None);
        // Shutdown refuses new pumps
        guard.pump_running = false;
        hub.shutdown_flag.store(true, Ordering::SeqCst);
        assert_eq!(hub.maybe_start_video_pump_locked(&mut guard, false), None);
        drop(guard);
        viewer.close();
    }

    #[test]
    fn control_request_fencing_enforces_ui_epoch_and_cli_serial_isolation() {
        let ident = ActiveSessionIdentity {
            serial: "PHONE_B".into(),
            hw_serial: "HW-B".into(),
            epoch: 5,
            transitioning: false,
        };
        // UI caller missing sessionEpoch -> 400 MISSING_SESSION_EPOCH even with expectedSerial
        assert_eq!(
            validate_control_request(&ident, None, Some("PHONE_B"), None, true),
            Err(SessionLeaseError::Missing)
        );
        // UI caller with stale epoch (e.g. Resume captured on Phone A before switch) -> 409 STALE_SESSION
        let stale = validate_control_request(&ident, Some(&json!(4)), Some("PHONE_A"), None, true)
            .unwrap_err();
        let (status, body) = stale.status_and_body();
        assert_eq!(status, 409);
        assert_eq!(body["code"], json!("STALE_SESSION"));
        assert_eq!(body["sessionEpoch"], json!(5));
        assert_eq!(body["activeSerial"], json!("PHONE_B"));
        // UI caller with matching epoch + serial -> Ok
        assert_eq!(
            validate_control_request(&ident, Some(&json!(5)), Some("PHONE_B"), None, true),
            Ok(())
        );
        // CLI/MCP caller without sessionEpoch MUST send expectedSerial
        assert_eq!(
            validate_control_request(&ident, None, None, None, false),
            Err(SessionLeaseError::Missing)
        );
        // CLI/MCP targeting Phone A after hub switched to Phone B -> 409 STALE_SESSION (never mutates B!)
        assert!(matches!(
            validate_control_request(&ident, None, Some("PHONE_A"), Some("HW-A"), false),
            Err(SessionLeaseError::Stale {
                current_epoch: 5,
                ..
            })
        ));
        // CLI/MCP targeting Phone B by exact serial -> Ok
        assert_eq!(
            validate_control_request(&ident, None, Some("PHONE_B"), None, false),
            Ok(())
        );
        // CLI/MCP targeting Phone B via its USB/Wi-Fi sibling alias sharing verified hw_serial -> Ok
        assert_eq!(
            validate_control_request(&ident, None, Some("192.168.1.50:5555"), Some("HW-B"), false),
            Ok(())
        );
        // Transitioning hub refuses CLI/MCP control mutation cleanly with 409
        let mut switching = ident.clone();
        switching.transitioning = true;
        assert!(matches!(
            validate_control_request(&switching, None, Some("PHONE_B"), None, false),
            Err(SessionLeaseError::Transitioning { .. })
        ));
    }

    #[test]
    fn mutex_in_flight_lease_never_blocks_health_or_control_behind_upload_and_switch() {
        let hub = Arc::new(test_hub("PHONE_A", "HW-A"));
        // Simulate a 60s upload holding an in-flight RAII session lease
        let upload_lease = hub
            .acquire_session_lease(Some(&json!(1)), Some("PHONE_A"))
            .expect("upload lease acquired");

        // Start a device switch waiting for the upload lease to drain via Condvar
        let sw_hub = Arc::clone(&hub);
        let sw_done = Arc::new(AtomicBool::new(false));
        let sw_done_c = Arc::clone(&sw_done);
        let switcher = thread::spawn(move || {
            let ep = sw_hub.begin_session_transition();
            sw_done_c.store(true, Ordering::SeqCst);
            ep
        });
        thread::sleep(Duration::from_millis(60));
        assert!(
            !sw_done.load(Ordering::SeqCst),
            "switch must still wait for upload lease to finish"
        );

        // Under the new nanosecond Mutex + Condvar design, `/api/health`, `/api/control-gate`,
        // `session_snapshot`, and `active_serial` NEVER block behind upload + waiting switch!
        let t0 = Instant::now();
        let snap = hub.session_snapshot();
        assert_eq!(snap.serial, "PHONE_A");
        assert!(snap.transitioning);
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "session_snapshot blocked behind upload+switch!"
        );
        // New device-scoped requests fail fast (409 transitioning) instead of hanging behind upload
        assert!(matches!(
            hub.acquire_session_lease(Some(&json!(snap.epoch)), Some("PHONE_A")),
            Err(SessionLeaseError::Transitioning { .. })
        ));

        drop(upload_lease);
        let switch_epoch = switcher.join().unwrap();
        assert!(sw_done.load(Ordering::SeqCst));
        assert_eq!(switch_epoch, 2);
    }

    #[test]
    fn browser_reload_grace_and_idle_shutdown_decision_matrix() {
        // Reconnect bumped viewer_grace_gen -> cancelled immediately (zero F5 flicker / release)
        assert_eq!(
            evaluate_reload_grace_expiry(false, false, 0, true, true, false),
            ReloadGraceAction::Cancelled
        );
        // Viewer already reconnected -> cancelled
        assert_eq!(
            evaluate_reload_grace_expiry(true, false, 1, true, true, false),
            ReloadGraceAction::Cancelled
        );
        // Native overlay owns window lifecycle -> cancelled
        assert_eq!(
            evaluate_reload_grace_expiry(true, false, 0, true, true, true),
            ReloadGraceAction::Cancelled
        );
        // Already shutting down -> cancelled
        assert_eq!(
            evaluate_reload_grace_expiry(true, true, 0, true, true, false),
            ReloadGraceAction::Cancelled
        );
        // Browser fallback (`auto_open_window && had_viewer && overlay_proxy.is_none()`) ->
        // cleanup display/user gate + schedule secondary 12s idle shutdown
        assert_eq!(
            evaluate_reload_grace_expiry(true, false, 0, true, true, false),
            ReloadGraceAction::CleanupAndScheduleIdleShutdown
        );
        // `--no-open` (`auto_open_window == false`) -> cleanup display/user gate ONLY, NEVER shutdown!
        assert_eq!(
            evaluate_reload_grace_expiry(true, false, 0, false, true, false),
            ReloadGraceAction::CleanupOnly
        );
        // Never had a viewer yet -> never idle-shutdown
        assert_eq!(
            evaluate_reload_grace_expiry(true, false, 0, true, false, false),
            ReloadGraceAction::CleanupOnly
        );
    }

    #[test]
    fn unix_pid_overflow_guard_rejects_zero_and_above_i32_max() {
        assert!(!is_valid_unix_pid(0));
        assert!(is_valid_unix_pid(1));
        assert!(is_valid_unix_pid(i32::MAX as u32));
        assert!(!is_valid_unix_pid((i32::MAX as u32) + 1));
        assert!(!is_valid_unix_pid(u32::MAX));
    }

    #[test]
    fn oversized_keyframe_above_4mib_is_rejected_and_requests_idr() {
        let mut q = ClientQueue::new();
        let huge_key = Arc::new(vec![0xAAu8; CLIENT_VIDEO_QUEUE_MAX_BYTES + 1]);
        assert!(
            q.push_video(1, true, &huge_key),
            "oversized keyframe must trigger IDR/resync request"
        );
        assert_eq!(q.video_count, 0);
        assert_eq!(q.video_bytes, 0);
        assert!(q.awaiting_keyframe);
    }

    #[test]
    fn extract_content_uri_parses_mediastore_scan_file_output() {
        assert_eq!(
            extract_content_uri("Result: Bundle[{uri=content://media/external/images/media/42}]")
                .as_deref(),
            Some("content://media/external/images/media/42")
        );
        assert_eq!(extract_content_uri("Result: Bundle[{uri=null}]"), None);
        assert_eq!(extract_content_uri("Broadcast completed: result=0"), None);

        // Concrete URI confirms scan with URI
        assert_eq!(
            parse_content_call_scan_output(
                "Result: Bundle[{uri=content://media/external/images/media/42}]"
            ),
            Some(Some("content://media/external/images/media/42".into()))
        );
        // Android 13-17 lazy Parcelable confirms scan even without unpacked URI
        assert_eq!(
            parse_content_call_scan_output(
                "Result: Bundle[{android.intent.extra.STREAM=Supplier{VAL_PARCELABLE@64+136}}]"
            ),
            Some(None)
        );
        assert_eq!(
            parse_content_call_scan_output("Result: Bundle[{uri=null}]"),
            None
        );
        assert_eq!(
            parse_content_call_scan_output("Broadcast completed: result=0"),
            None
        );
    }
}
