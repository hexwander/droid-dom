use crate::adb::{
    AdbDeviceInfo, DaemonClient, PrivilegeMode, atomic_write_file, check_agent_ok,
    list_adb_devices_detailed, resolve_serial, state_cache_path_for_scope,
};
use crate::adb_ops;
use crate::cdp;
use crate::compiler::{
    CdpAttachment, PersistedSessionState, RawSnapshot, compile_semantic_dom, compute_diff,
};
use crate::connect;
use crate::fleet;
use crate::live::{self, UiMode};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::time::{Duration, Instant};

const MAX_RPC_CONTENT_LENGTH: usize = 16 * 1024 * 1024; // 16 MiB
const VISUAL_BACKOFF_SECS: u64 = 60;
const DEFAULT_HANDOFF_WAIT_TIMEOUT_S: u64 = 45;
const MAX_HANDOFF_WAIT_TIMEOUT_S: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcFraming {
    Newline,
    ContentLength,
}

#[derive(Debug)]
enum RpcReadEvent {
    Message(Value, RpcFraming),
    ParseError(RpcFraming, String),
    InvalidRequest(RpcFraming, String),
    OversizedFrame(RpcFraming, String),
    Eof,
}

struct McpSession {
    default_serial: Option<String>,
    privilege: PrivilegeMode,
    ui_mode: UiMode,
    ui_port: u16,
    /// Only Visual Decks actually spawned by THIS MCP session (`serial -> instance_id`).
    /// Adopted CLI/user Live Decks are intentionally NOT tracked here so MCP EOF never kills them.
    owned_visual_decks: BTreeMap<String, String>,
    visual_failure_backoff: HashMap<String, Instant>,
    dismissal_notified_serials: BTreeSet<String>,
    pending_dismissal_notice: Option<String>,
}

impl McpSession {
    fn new(
        default_serial: Option<String>,
        privilege: PrivilegeMode,
        ui_mode: UiMode,
        ui_port: u16,
    ) -> Self {
        Self {
            default_serial,
            privilege,
            ui_mode,
            ui_port,
            owned_visual_decks: BTreeMap::new(),
            visual_failure_backoff: HashMap::new(),
            dismissal_notified_serials: BTreeSet::new(),
            pending_dismissal_notice: None,
        }
    }

    fn record_dismissal_notice_once(&mut self, serial: &str) {
        if self.dismissal_notified_serials.insert(serial.to_string()) {
            let notice = format!(
                "Visual mirror for {} was dismissed by user; call android_set_mode(mode='visual') to reopen.",
                serial
            );
            eprintln!("[DroidDOM MCP] {}", notice);
            self.pending_dismissal_notice = Some(notice);
        }
    }

    fn take_pending_dismissal_notice(&mut self) -> Option<String> {
        self.pending_dismissal_notice.take()
    }

    fn ensure_visual_deck_best_effort(&mut self, serial: &str) {
        if live::is_user_dismissed(serial) {
            self.record_dismissal_notice_once(serial);
            return;
        }
        if let Some(failed_at) = self.visual_failure_backoff.get(serial)
            && failed_at.elapsed() < Duration::from_secs(VISUAL_BACKOFF_SECS)
        {
            return;
        }
        match live::ensure_background_visual_deck_detailed(
            Some(serial),
            self.privilege,
            self.ui_port,
            true,
            Some(std::process::id()),
            false,
        ) {
            Ok(outcome) => {
                self.visual_failure_backoff.remove(serial);
                self.dismissal_notified_serials.remove(serial);
                if outcome.spawned_by_caller {
                    self.owned_visual_decks
                        .insert(serial.to_string(), outcome.instance_id);
                }
            }
            Err(err) => {
                let lower = err.to_ascii_lowercase();
                if lower.contains("dismissed") {
                    self.record_dismissal_notice_once(serial);
                    return;
                }
                eprintln!(
                    "[DroidDOM MCP] Visual Deck unavailable for {} ({}); continuing headless.",
                    serial, err
                );
                self.visual_failure_backoff
                    .insert(serial.to_string(), Instant::now());
            }
        }
    }

    fn shutdown_owned_visual_decks(&mut self) {
        let owned = std::mem::take(&mut self.owned_visual_decks);
        for (serial, instance_id) in owned {
            let _ = live::stop_background_visual_deck_if_instance(&serial, &instance_id);
        }
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        self.shutdown_owned_visual_decks();
    }
}

fn read_rpc_message<R: BufRead>(reader: &mut R) -> io::Result<RpcReadEvent> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(RpcReadEvent::Eof);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // 1. Standard MCP 2024-11-05 / 2025-03-26 stdio framing: newline-delimited JSON
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            return match serde_json::from_str::<Value>(trimmed) {
                Ok(val) => Ok(RpcReadEvent::Message(val, RpcFraming::Newline)),
                Err(e) => Ok(RpcReadEvent::ParseError(
                    RpcFraming::Newline,
                    format!("Malformed JSON message: {}", e),
                )),
            };
        }

        // 2. Legacy LSP-style Content-Length header framing (used by older MCP/LSP hosts)
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            let len_res = rest.trim().parse::<usize>();

            // Consume remaining headers up to blank line
            loop {
                let mut hdr = String::new();
                let hn = reader.read_line(&mut hdr)?;
                if hn == 0 || hdr.trim().is_empty() {
                    break;
                }
            }

            let len = match len_res {
                Ok(l) => l,
                Err(e) => {
                    return Ok(RpcReadEvent::InvalidRequest(
                        RpcFraming::ContentLength,
                        format!("Invalid Content-Length header: {}", e),
                    ));
                }
            };

            if len > MAX_RPC_CONTENT_LENGTH {
                return Ok(RpcReadEvent::OversizedFrame(
                    RpcFraming::ContentLength,
                    format!(
                        "Content-Length {} exceeds maximum allowed {} bytes",
                        len, MAX_RPC_CONTENT_LENGTH
                    ),
                ));
            }

            let mut buf = vec![0u8; len];
            match reader.read_exact(&mut buf) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(RpcReadEvent::Eof);
                }
                Err(e) => return Err(e),
            }

            return match serde_json::from_slice::<Value>(&buf) {
                Ok(val) => Ok(RpcReadEvent::Message(val, RpcFraming::ContentLength)),
                Err(e) => Ok(RpcReadEvent::ParseError(
                    RpcFraming::ContentLength,
                    format!("Malformed JSON body: {}", e),
                )),
            };
        }

        // Ignore auxiliary MIME headers (e.g. Content-Type before Content-Length)
        if lower.starts_with("content-type:") {
            continue;
        }

        return Ok(RpcReadEvent::ParseError(
            RpcFraming::Newline,
            format!(
                "Unrecognized framing line: {}",
                trimmed.chars().take(64).collect::<String>()
            ),
        ));
    }
}

fn write_rpc_message<W: Write>(
    writer: &mut W,
    payload: &Value,
    framing: RpcFraming,
) -> io::Result<()> {
    let serialized = serde_json::to_string(payload).map_err(io::Error::other)?;
    match framing {
        RpcFraming::Newline => {
            writeln!(writer, "{}", serialized)?;
        }
        RpcFraming::ContentLength => {
            write!(
                writer,
                "Content-Length: {}\r\n\r\n{}",
                serialized.len(),
                serialized
            )?;
        }
    }
    writer.flush()
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

fn parse_flexible_ref(val: Option<&Value>) -> Result<usize, String> {
    match val {
        Some(Value::Number(n)) => {
            let v = n.as_u64().ok_or_else(|| {
                "Invalid numeric ref_id (expected non-negative integer)".to_string()
            })?;
            usize::try_from(v).map_err(|_| "ref_id out of range".to_string())
        }
        Some(Value::String(s)) => s
            .trim()
            .trim_start_matches('@')
            .trim_start_matches('r')
            .trim_start_matches('#')
            .parse::<usize>()
            .map_err(|_| format!("Invalid ref_id '{}'; expected integer e.g. 10", s)),
        _ => Err("Missing required parameter `ref_id`".into()),
    }
}

pub(crate) fn validate_scroll_direction(dir: &str) -> Result<&'static str, String> {
    match dir.trim().to_ascii_lowercase().as_str() {
        "down" => Ok("down"),
        "up" => Ok("up"),
        "left" => Ok("left"),
        "right" => Ok("right"),
        "forward" => Ok("forward"),
        "backward" => Ok("backward"),
        other => Err(format!(
            "Invalid scroll direction '{}'. Expected one of: down, up, left, right, forward, backward.",
            other
        )),
    }
}

pub(crate) fn parse_android_keycode_str(raw: &str) -> Result<i32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Keycode cannot be empty".into());
    }
    if let Ok(code) = trimmed.parse::<i32>() {
        if (0..=1024).contains(&code) {
            return Ok(code);
        }
        return Err(format!("Keycode {} out of valid range (0..=1024)", code));
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "home" => Ok(3),
        "back" => Ok(4),
        "up" | "dpad_up" => Ok(19),
        "down" | "dpad_down" => Ok(20),
        "left" | "dpad_left" => Ok(21),
        "right" | "dpad_right" => Ok(22),
        "center" | "dpad_center" => Ok(23),
        "vol_up" | "volume_up" => Ok(24),
        "vol_down" | "volume_down" => Ok(25),
        "power" => Ok(26),
        "tab" => Ok(61),
        "space" => Ok(62),
        "enter" | "return" => Ok(66),
        "del" | "backspace" => Ok(67),
        "esc" | "escape" => Ok(111),
        "forward_del" | "delete" => Ok(112),
        "recents" | "overview" | "app_switch" => Ok(187),
        "paste" => Ok(279),
        other => Err(format!(
            "Unknown key '{}'. Pass an Android KeyEvent integer or name (enter, back, home, recents, del, esc, tab, space, up, down, left, right).",
            other
        )),
    }
}

fn parse_mcp_keycode(val: Option<&Value>) -> Result<i32, String> {
    match val {
        Some(Value::Number(n)) => {
            let raw = n
                .as_i64()
                .ok_or_else(|| "Invalid numeric keycode".to_string())?;
            let code = i32::try_from(raw)
                .map_err(|_| format!("Keycode {} out of i32 range", raw))?;
            if (0..=1024).contains(&code) {
                Ok(code)
            } else {
                Err(format!("Keycode {} out of valid range (0..=1024)", code))
            }
        }
        Some(Value::String(s)) => parse_android_keycode_str(s),
        _ => Err("Missing required parameter `keycode` (integer or named key e.g. 'enter', 'back', 'home')".into()),
    }
}

pub(crate) fn validate_port_u64(raw: u64) -> Result<u16, String> {
    let port = u16::try_from(raw)
        .map_err(|_| format!("Invalid port {}: must be between 1 and 65535", raw))?;
    if port == 0 {
        return Err("Invalid port 0: must be between 1 and 65535".into());
    }
    Ok(port)
}

pub(crate) fn validate_screen_power_mode(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok("off"),
        "on" => Ok("on"),
        other => Err(format!(
            "Invalid screen-power mode '{}'. Expected 'off' or 'on'.",
            other
        )),
    }
}

pub(crate) fn validate_rotate_mode(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "toggle" => Ok("toggle"),
        "0" => Ok("0"),
        "90" => Ok("90"),
        "180" => Ok("180"),
        "270" => Ok("270"),
        "auto" => Ok("auto"),
        other => Err(format!(
            "Invalid rotate mode '{}'. Expected one of: toggle, 0, 90, 180, 270, auto.",
            other
        )),
    }
}

fn android_system_daemon_command(
    action: &str,
    target: Option<&str>,
) -> Result<Option<String>, String> {
    match action {
        "screen_off" => Ok(Some("screen_power\toff".to_string())),
        "screen_on" => Ok(Some("screen_power\ton".to_string())),
        "rotate" => {
            let mode = validate_rotate_mode(target.unwrap_or("toggle"))?;
            Ok(Some(format!("rotate\t{}", mode)))
        }
        _ => Ok(None),
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct EnrichedDeviceRow {
    pub serial: String,
    pub ok: bool,
    pub state: String,
    pub transport: String,
    pub model: String,
    pub android_version: String,
    pub android_sdk: String,
    pub rom: String,
    pub privilege: String,
    pub screen: String,
    pub warm_rtt_ms: f64,
    pub webview_sockets: usize,
    pub hw_serial: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WifiDisconnectPlan {
    Target(String),
    All,
}

pub(crate) fn is_wireless_serial(serial: &str) -> bool {
    let s = serial.trim();
    s.contains(':') || s.contains("_adb-tls-connect._tcp") || s.contains("._tcp")
}

pub(crate) fn resolve_wifi_disconnect_plan(
    host_port: Option<&str>,
    serial: Option<&str>,
    disconnect_all: bool,
) -> Result<WifiDisconnectPlan, String> {
    let hp = host_port.map(str::trim).filter(|s| !s.is_empty());
    let ser = serial.map(str::trim).filter(|s| !s.is_empty());

    if disconnect_all {
        if hp.is_some() {
            return Err(
                "Cannot combine `--all` / `all: true` with a specific `host_port`; omit `host_port` to disconnect all wireless ADB devices."
                    .into(),
            );
        }
        return Ok(WifiDisconnectPlan::All);
    }

    if let Some(target) = hp {
        return Ok(WifiDisconnectPlan::Target(target.to_string()));
    }

    if let Some(s) = ser {
        if is_wireless_serial(s) {
            return Ok(WifiDisconnectPlan::Target(s.to_string()));
        }
        return Err(format!(
            "Target serial '{}' is a USB device, not a wireless ADB endpoint. Pass an explicit `<ip:port>` target (or `--all` / `all: true` to disconnect all wireless devices).",
            s
        ));
    }

    Err(
        "Refusing to disconnect all wireless ADB devices implicitly. Pass an explicit `<ip:port>` (or a wireless `-s <serial>`), or pass `--all` / `all: true` to disconnect every wireless device."
            .into(),
    )
}

fn infer_transport(serial: &str) -> &'static str {
    if is_wireless_serial(serial) {
        "wifi"
    } else {
        "usb"
    }
}

fn extract_android_version_from_sdk(android_sdk: &str) -> String {
    let trimmed = android_sdk.trim();
    if let Some(rest) = trimmed.strip_prefix("Android ") {
        let ver = rest.split_whitespace().next().unwrap_or("");
        if !ver.is_empty() && ver != "?" && ver != "-" {
            return ver.to_string();
        }
    }
    String::new()
}

fn merge_fleet_with_adb_details(
    fleet_rows: Vec<fleet::FleetDeviceRow>,
    adb_details: Vec<AdbDeviceInfo>,
) -> Vec<EnrichedDeviceRow> {
    let mut details_by_serial: HashMap<String, AdbDeviceInfo> = HashMap::new();
    for info in &adb_details {
        details_by_serial.insert(info.serial.clone(), info.clone());
    }

    let mut seen = BTreeSet::new();
    let mut merged = Vec::with_capacity(fleet_rows.len().max(adb_details.len()));

    for row in fleet_rows {
        seen.insert(row.serial.clone());
        let info = details_by_serial.get(&row.serial);
        let transport = info
            .map(|d| d.transport.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| infer_transport(&row.serial).to_string());
        let state = info
            .map(|d| d.state.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "device".to_string());
        let model = if !row.model.is_empty() && row.model != "-" {
            row.model
        } else {
            info.map(|d| d.model.clone())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "-".to_string())
        };
        let android_version = info
            .map(|d| d.android_version.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| extract_android_version_from_sdk(&row.android_sdk));
        let hw_serial = info.map(|d| d.hw_serial.clone()).unwrap_or_default();

        merged.push(EnrichedDeviceRow {
            serial: row.serial,
            ok: row.ok,
            state,
            transport,
            model,
            android_version,
            android_sdk: row.android_sdk,
            rom: row.rom,
            privilege: row.privilege,
            screen: row.screen,
            warm_rtt_ms: row.warm_rtt_ms,
            webview_sockets: row.webview_sockets,
            hw_serial,
            note: row.note,
        });
    }

    for info in adb_details {
        if seen.contains(&info.serial) || info.state == "device" {
            continue;
        }
        let transport = if info.transport.is_empty() {
            infer_transport(&info.serial).to_string()
        } else {
            info.transport
        };
        let model = if info.model.is_empty() {
            "-".to_string()
        } else {
            info.model
        };
        let note = format!("ADB state: {}", info.state);
        merged.push(EnrichedDeviceRow {
            serial: info.serial,
            ok: false,
            state: info.state,
            transport,
            model,
            android_version: info.android_version,
            android_sdk: "-".to_string(),
            rom: "-".to_string(),
            privilege: "-".to_string(),
            screen: "-".to_string(),
            warm_rtt_ms: 0.0,
            webview_sockets: 0,
            hw_serial: info.hw_serial,
            note,
        });
    }

    merged
}

pub(crate) fn list_enriched_fleet_devices(
    privilege: PrivilegeMode,
    fix_oem: bool,
) -> Result<Vec<EnrichedDeviceRow>, String> {
    let adb_details = list_adb_devices_detailed(true)?;
    let has_online = adb_details.iter().any(|d| d.state == "device");
    let fleet_rows = if has_online {
        fleet::inspect_fleet_parallel(privilege, fix_oem)?
    } else {
        Vec::new()
    };
    Ok(merge_fleet_with_adb_details(fleet_rows, adb_details))
}

pub(crate) fn check_daemon_action_ok(resp_json: &str, surface: &str) -> Result<Value, String> {
    match check_agent_ok(resp_json) {
        Ok(val) => Ok(val),
        Err(err_msg) => {
            if let Ok(v) = serde_json::from_str::<Value>(resp_json) {
                let code = v
                    .get("err")
                    .or_else(|| v.get("error"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                if code == "STALE_REF" || err_msg.contains("STALE_REF") {
                    let expected = v.get("expectedEpoch").and_then(|x| x.as_u64());
                    let got = v.get("gotEpoch").and_then(|x| x.as_u64());
                    let refresh_hint = if surface == "mcp" {
                        "Call `android_snapshot` again to refresh @ref IDs."
                    } else {
                        "Run `droiddom snapshot` again to refresh @ref IDs."
                    };
                    return Err(match (expected, got) {
                        (Some(exp), Some(g)) => format!(
                            "STALE_REF: UI changed since cached snapshot (expected epoch {}, got {}). {}",
                            exp, g, refresh_hint
                        ),
                        _ => format!(
                            "STALE_REF: cached @ref is stale because the UI updated. {}",
                            refresh_hint
                        ),
                    });
                }
            }
            Err(err_msg)
        }
    }
}

fn check_cdp_action_ok(resp: &str) -> Result<String, String> {
    if resp.trim_start().starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(resp)
        && v.get("ok").and_then(|b| b.as_bool()) == Some(false)
    {
        let err = v
            .get("error")
            .or_else(|| v.get("err"))
            .and_then(|s| s.as_str())
            .unwrap_or("CDP action failed");
        return Err(err.to_string());
    }
    Ok(resp.to_string())
}

fn has_human_delivery_channel(resp_json: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(resp_json) else {
        return false;
    };
    let Some(arr) = val.get("delivered_via").and_then(|v| v.as_array()) else {
        return false;
    };
    arr.iter()
        .filter_map(|v| v.as_str())
        .any(|ch| !ch.trim().is_empty() && !ch.eq_ignore_ascii_case("none"))
}

fn default_mcp_ui_port() -> u16 {
    env::var("DROIDDOM_LIVE_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(0)
}

pub fn run_mcp_stdio_server(
    default_serial: Option<String>,
    mode: PrivilegeMode,
    ui_mode: UiMode,
) -> Result<(), String> {
    run_mcp_stdio_server_with_port(default_serial, mode, ui_mode, default_mcp_ui_port())
}

pub fn run_mcp_stdio_server_with_port(
    default_serial: Option<String>,
    mode: PrivilegeMode,
    ui_mode: UiMode,
    ui_port: u16,
) -> Result<(), String> {
    let mut session = McpSession::new(default_serial, mode, ui_mode, ui_port);

    if session.ui_mode == UiMode::Visual
        && let Ok(serial) = resolve_serial(session.default_serial.as_deref())
    {
        session.ensure_visual_deck_best_effort(&serial);
    }

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout = io::stdout();

    loop {
        match read_rpc_message(&mut reader) {
            Ok(RpcReadEvent::Eof) => break,
            Ok(RpcReadEvent::ParseError(framing, msg)) => {
                let err = jsonrpc_error(Value::Null, -32700, msg);
                write_rpc_message(&mut stdout, &err, framing).map_err(|e| e.to_string())?;
            }
            Ok(RpcReadEvent::InvalidRequest(framing, msg)) => {
                let err = jsonrpc_error(Value::Null, -32600, msg);
                write_rpc_message(&mut stdout, &err, framing).map_err(|e| e.to_string())?;
            }
            Ok(RpcReadEvent::OversizedFrame(framing, msg)) => {
                let err = jsonrpc_error(Value::Null, -32600, msg);
                let _ = write_rpc_message(&mut stdout, &err, framing);
                break;
            }
            Ok(RpcReadEvent::Message(payload, framing)) => {
                if let Some(response) = process_rpc_payload(&mut session, &payload) {
                    write_rpc_message(&mut stdout, &response, framing)
                        .map_err(|e| e.to_string())?;
                }
            }
            Err(e) => {
                session.shutdown_owned_visual_decks();
                return Err(e.to_string());
            }
        }
    }

    session.shutdown_owned_visual_decks();
    Ok(())
}

fn process_rpc_payload(session: &mut McpSession, payload: &Value) -> Option<Value> {
    match payload {
        Value::Array(items) => {
            if items.is_empty() {
                return Some(jsonrpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: empty JSON-RPC batch",
                ));
            }
            let mut responses = Vec::new();
            for item in items {
                if let Some(resp) = process_single_rpc_request(session, item) {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                None
            } else {
                Some(Value::Array(responses))
            }
        }
        Value::Object(_) => process_single_rpc_request(session, payload),
        _ => Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON object or batch array",
        )),
    }
}

fn process_single_rpc_request(session: &mut McpSession, req: &Value) -> Option<Value> {
    let Some(obj) = req.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: request entry must be a JSON object",
        ));
    };

    // In JSON-RPC 2.0, notifications omit `id` completely; `"id": null` is NOT a notification.
    let req_id = obj.get("id").cloned()?;
    let Some(method) = obj.get("method").and_then(|m| m.as_str()) else {
        return Some(jsonrpc_error(
            req_id,
            -32600,
            "Invalid Request: missing string `method`",
        ));
    };

    let response = match method {
        "initialize" => {
            let client_proto = req
                .pointer("/params/protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            let negotiated = match client_proto {
                "2025-03-26" | "2025-06-18" => client_proto,
                _ => "2024-11-05",
            };
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": negotiated,
                    "capabilities": { "tools": {} },
                    "instructions": MCP_SERVER_INSTRUCTIONS,
                    "serverInfo": {
                        "name": "droiddom",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })
        }
        "ping" => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        }),
        "resources/list" => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "resources": [] }
        }),
        "prompts/list" => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "prompts": [] }
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": mcp_tool_definitions()
            }
        }),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(json!({}));
            let Some(tool_name) = params.get("name").and_then(|n| n.as_str()) else {
                return Some(jsonrpc_error(
                    req_id,
                    -32602,
                    "Invalid params: missing tool `name`",
                ));
            };
            if !is_known_tool(tool_name) {
                return Some(jsonrpc_error(
                    req_id,
                    -32602,
                    format!("Unknown tool: {}", tool_name),
                ));
            }
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            if !args.is_object() {
                return Some(jsonrpc_error(
                    req_id,
                    -32602,
                    "Invalid params: `arguments` must be a JSON object",
                ));
            }

            if tool_name == "android_screenshot" {
                handle_screenshot_tool(session, req_id, &args)
            } else {
                match handle_tool_call(session, tool_name, &args) {
                    Ok(mut text) => {
                        if let Some(notice) = session.take_pending_dismissal_notice() {
                            text.push_str("\n[Note: ");
                            text.push_str(&notice);
                            text.push(']');
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "content": [{ "type": "text", "text": text }]
                            }
                        })
                    }
                    Err(err_msg) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": err_msg }]
                        }
                    }),
                }
            }
        }
        _ => jsonrpc_error(req_id, -32601, format!("Method not found: {}", method)),
    };

    Some(response)
}

const MCP_SERVER_INSTRUCTIONS: &str = "\
DroidDOM Android automation rules:
1. Snapshot grammar: `@id [role:flags] \"label\" -> url #res (cx,cy)`. Header shows `screen=WxH rot=<deg> <portrait|landscape>` and `epoch`.
2. `@ref` lifetime: every `@id` is bound to the latest snapshot epoch and expires on the next `android_snapshot` or screen change; if `STALE_REF` is returned, re-run `android_snapshot` before retrying.
3. Coordinate space: `android_tap` and `android_swipe` ALWAYS take raw physical display pixels (matching `screen=WxH` in `android_snapshot` and `physical` in `android_screenshot`). When reading `android_screenshot` images, divide image coordinates by `scale` before calling `android_tap`/`android_swipe`.
4. Human handoff: call `android_handoff` (pass `wait: true` to block until resumed) on CAPTCHA, 2FA, login, or payment screens; use `android_control_status` to inspect current control mode. All mutating and sensitive read tools fail with `[DROID_USER_IN_CONTROL]` while human control is active.
5. Display & multi-device: `android_list_devices` reports `transport` (`usb`|`wifi`), `state`, `model`, and `android_version`; pass `serial` when multiple devices are attached. Use `android_system` with `screen_off`/`screen_on` for Screen-Off Mirroring or `rotate` (`toggle`|`0`|`90`|`180`|`270`|`auto`) to control screen orientation.";

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "android_list_devices"
            | "android_set_mode"
            | "android_control_status"
            | "android_open"
            | "android_snapshot"
            | "android_screenshot"
            | "android_click"
            | "android_type"
            | "android_scroll"
            | "android_tap"
            | "android_swipe"
            | "android_key"
            | "android_wake"
            | "android_handoff"
            | "android_webview_eval"
            | "android_clipboard"
            | "android_app"
            | "android_file"
            | "android_wifi_adb"
            | "android_system"
    )
}

fn handle_screenshot_tool(session: &mut McpSession, req_id: Value, args: &Value) -> Value {
    let target_serial = args
        .get("serial")
        .and_then(|v| v.as_str())
        .or(session.default_serial.as_deref());
    let serial = match resolve_serial(target_serial) {
        Ok(s) => s,
        Err(e) => {
            return json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": true,
                    "content": [{ "type": "text", "text": e }]
                }
            });
        }
    };
    if let Err(e) = check_mcp_gate(&serial, session, true) {
        return json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "isError": true,
                "content": [{ "type": "text", "text": e }]
            }
        });
    }

    let max_w_raw = args
        .get("max_width")
        .and_then(|v| v.as_i64())
        .unwrap_or(720);
    let max_w = match i32::try_from(max_w_raw) {
        Ok(v) if (0..=4096).contains(&v) => v,
        _ => {
            return json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": true,
                    "content": [{ "type": "text", "text": format!("Invalid max_width {}: expected 0..=4096", max_w_raw) }]
                }
            });
        }
    };

    let out_p = args
        .get("output_path")
        .and_then(|v| v.as_str())
        .map(std::path::PathBuf::from);

    match adb_ops::capture_screenshot(
        Some(&serial),
        session.privilege,
        out_p.as_deref(),
        max_w,
        82,
        false,
    ) {
        Ok(shot) => {
            let phys_w = if shot.phys_w > 0 {
                shot.phys_w as i64
            } else {
                shot.orig_width
            };
            let phys_h = if shot.phys_h > 0 {
                shot.phys_h as i64
            } else {
                shot.orig_height
            };
            let scale = if phys_w > 0 && shot.width > 0 {
                shot.width as f64 / phys_w as f64
            } else {
                1.0
            };
            let mut caption = format!(
                "Captured screenshot in {:.1}ms | physical: {}x{}, image: {}x{}, scale: {:.3}, rotation: {} | saved: {}",
                shot.elapsed_ms,
                phys_w,
                phys_h,
                shot.width,
                shot.height,
                scale,
                shot.rotation,
                shot.path.display()
            );
            if let Some(notice) = session.take_pending_dismissal_notice() {
                caption.push_str("\n[Note: ");
                caption.push_str(&notice);
                caption.push(']');
            }
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [
                        {
                            "type": "text",
                            "text": caption
                        },
                        {
                            "type": "image",
                            "data": shot.base64_data,
                            "mimeType": shot.mime
                        }
                    ]
                }
            })
        }
        Err(err_msg) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "isError": true,
                "content": [{ "type": "text", "text": err_msg }]
            }
        }),
    }
}

fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "android_list_devices",
            "description": "List attached Android devices with USB/Wi-Fi transport, ADB state (`device`/`offline`/`unauthorized`), model, Android version, SDK, ROM, privilege tier, screen size, warm ping RTT, and WebView sockets.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "android_set_mode",
            "description": "Switch a device between zero-UI `headless` mode and `visual` mode (opens per-device transparent 60fps desktop mirror).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "mode": { "type": "string", "enum": ["headless", "visual"] }
                },
                "required": ["mode"]
            }
        },
        {
            "name": "android_control_status",
            "description": "Read current human/agent control gate state (`agent`, `user`, or `handoff`) and reason for a device.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" }
                }
            }
        },
        {
            "name": "android_open",
            "description": "Launch an Android app package, activity component, URL (prefers Chromium/WebView browser), Settings alias, or package keyword.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "target": { "type": "string", "description": "URL, settings alias, package, component, or keyword" },
                    "label": { "type": "string", "description": "Short action label shown in Visual Mode" }
                },
                "required": ["target"]
            }
        },
        {
            "name": "android_snapshot",
            "description": "Capture a Z-order-culled semantic @ref UI tree (Native, Compose, Flutter, WebView AXTree, optional CDP) with epoch and screen metadata.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "display_id": { "type": "integer", "description": "Optional foldable/external display ID" },
                    "wake_if_needed": { "type": "boolean", "description": "Wake screen before capture when agent is in control (default: true)" },
                    "cdp": { "type": "boolean", "description": "Splice live WebView DOM over Chrome DevTools Protocol" },
                    "diff": { "type": "boolean", "description": "Return added/removed delta against previous snapshot" }
                }
            }
        },
        {
            "name": "android_screenshot",
            "description": "Capture an in-memory screenshot (inline image + physical/image/scale/rotation metadata) for canvas, games, maps, or non-DOM views.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "max_width": { "type": "integer", "default": 720, "description": "Max width in px (0 = full physical resolution)" },
                    "output_path": { "type": "string", "description": "Optional local path to save the screenshot" }
                }
            }
        },
        {
            "name": "android_click",
            "description": "Click or long-press an @ref element from the latest `android_snapshot` (epoch-checked for native/virtual nodes and target-scoped for CDP).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "ref_id": { "type": ["integer", "string"], "description": "@ref ID from latest android_snapshot" },
                    "long_press": { "type": "boolean" },
                    "label": { "type": "string" }
                },
                "required": ["ref_id"]
            }
        },
        {
            "name": "android_type",
            "description": "Type UTF-8 text (preserving newlines) into an @ref input, with optional `clear` before typing and `submit` (Enter) after.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "ref_id": { "type": ["integer", "string"] },
                    "text": { "type": "string" },
                    "clear": { "type": "boolean", "default": false, "description": "Clear existing text before inserting" },
                    "submit": { "type": "boolean", "default": false, "description": "Send Enter key after typing" },
                    "label": { "type": "string" }
                },
                "required": ["ref_id", "text"]
            }
        },
        {
            "name": "android_scroll",
            "description": "Scroll a scrollable @ref container in a validated direction (`down`, `up`, `left`, `right`, `forward`, or `backward`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "ref_id": { "type": ["integer", "string"] },
                    "direction": { "type": "string", "enum": ["down", "up", "left", "right", "forward", "backward"], "default": "down" },
                    "label": { "type": "string" }
                },
                "required": ["ref_id"]
            }
        },
        {
            "name": "android_tap",
            "description": "Tap raw physical display pixel coordinates (x, y) directly; see `screen` in snapshot or `physical`/`scale` in screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "x": { "type": "number", "description": "Physical display X coordinate" },
                    "y": { "type": "number", "description": "Physical display Y coordinate" },
                    "label": { "type": "string" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "android_swipe",
            "description": "Swipe between raw physical pixel coordinates (x1, y1) and (x2, y2) with duration clamped to 30..5000ms.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "x1": { "type": "number" },
                    "y1": { "type": "number" },
                    "x2": { "type": "number" },
                    "y2": { "type": "number" },
                    "duration_ms": { "type": "integer", "default": 260, "minimum": 30, "maximum": 5000 },
                    "label": { "type": "string" }
                },
                "required": ["x1", "y1", "x2", "y2"]
            }
        },
        {
            "name": "android_key",
            "description": "Send an Android KeyEvent integer or named key (`enter`, `back`, `home`, `recents`, `del`, `esc`, `tab`, `space`, `up`, `down`, `left`, `right`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "keycode": { "type": ["integer", "string"], "description": "Keycode integer (e.g. 4) or name (e.g. 'back', 'enter', 'home')" },
                    "label": { "type": "string" }
                },
                "required": ["keycode"]
            }
        },
        {
            "name": "android_wake",
            "description": "Wake a sleeping display and dismiss a non-PIN swipe keyguard.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" }
                }
            }
        },
        {
            "name": "android_handoff",
            "description": "Pause automation and notify the human operator for CAPTCHA, 2FA, login, or payment; pass `wait: true` to block up to `timeout_s` (returns non-error `still_waiting: true` on timeout).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "reason": { "type": "string", "description": "Prompt shown to the human operator" },
                    "wait": { "type": "boolean", "default": false, "description": "Block until human resumes control" },
                    "timeout_s": { "type": "integer", "default": 45, "minimum": 5, "maximum": 300, "description": "Max wait seconds when wait=true (default 45s to fit MCP tool timeouts)" }
                },
                "required": ["reason"]
            }
        },
        {
            "name": "android_webview_eval",
            "description": "Evaluate JavaScript inside an active Android WebView/Chrome DevTools socket.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "socket": { "type": "string", "description": "Abstract DevTools socket name" },
                    "page_index": { "type": "integer", "default": 0 },
                    "expression": { "type": "string", "description": "JavaScript expression to evaluate" }
                },
                "required": ["socket", "expression"]
            }
        },
        {
            "name": "android_clipboard",
            "description": "Get or set the Android device clipboard (UTF-8). Blocked during human handoff.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["get", "set"] },
                    "text": { "type": "string", "description": "Text to copy when action='set'" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_app",
            "description": "Inspect or manage installed apps (`list`, `current`, `info`, `stop`, `clear` [wipes all app data], `install`, `uninstall`).",
            "annotations": { "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["list", "current", "info", "stop", "clear", "install", "uninstall"] },
                    "target": { "type": "string", "description": "Package name, filter keyword (list), or local APK path (install)" },
                    "scope": { "type": "string", "enum": ["third-party", "all", "system"], "default": "third-party" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_file",
            "description": "Push (with MediaScanner refresh), pull, list, or delete files on Android storage.",
            "annotations": { "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["push", "pull", "ls", "rm"] },
                    "local_path": { "type": "string" },
                    "remote_path": { "type": "string", "description": "Remote device path (defaults to /sdcard/Pictures/ on push)" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_wifi_adb",
            "description": "Manage Wireless ADB (`enable` USB-to-Wi-Fi, `pair`, `connect`, `disconnect` [targeted by `host_port`/wireless `serial`, or `all: true` for all], `ip`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["enable", "pair", "connect", "disconnect", "ip"] },
                    "host_port": { "type": "string", "description": "ip:port endpoint for pair/connect/disconnect (for disconnect, falls back to wireless `serial` if omitted)" },
                    "code": { "type": "string", "description": "6-digit pairing code for Android 11+ pair" },
                    "port": { "type": "integer", "default": 5555, "minimum": 1, "maximum": 65535 },
                    "all": { "type": "boolean", "default": false, "description": "Set true with action='disconnect' to explicitly disconnect ALL wireless ADB devices" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_system",
            "description": "Control statusbar (`notifications`, `quick-settings`, `collapse`), display power (`screen_off` for Screen-Off Mirroring, `screen_on`), screen rotation (`rotate` with `target` in `toggle|0|90|180|270|auto`), or run `logcat`, `prop`, or bounded `shell`.",
            "annotations": { "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": {
                        "type": "string",
                        "enum": [
                            "notifications",
                            "quick-settings",
                            "collapse",
                            "screen_off",
                            "screen_on",
                            "rotate",
                            "logcat",
                            "prop",
                            "shell"
                        ]
                    },
                    "target": {
                        "type": "string",
                        "description": "Rotate mode (`toggle`|`0`|`90`|`180`|`270`|`auto`, default `toggle`), property key (`prop`), package filter (`logcat`), or command (`shell`)"
                    },
                    "lines": { "type": "integer", "default": 80, "minimum": 1, "maximum": 500 },
                    "crash_only": { "type": "boolean", "default": false }
                },
                "required": ["action"]
            }
        }
    ])
}

fn check_mcp_gate(serial: &str, session: &mut McpSession, gate: bool) -> Result<(), String> {
    if session.ui_mode == UiMode::Visual {
        session.ensure_visual_deck_best_effort(serial);
    }
    if gate {
        live::enforce_live_control_gate(serial)?;
    }
    Ok(())
}

fn send_mcp_telemetry(serial: &str, ui_mode: UiMode, event: Value) {
    if ui_mode != UiMode::Headless {
        live::emit_live_telemetry(serial, event);
    }
}

fn handle_tool_call(
    session: &mut McpSession,
    tool_name: &str,
    args: &Value,
) -> Result<String, String> {
    if tool_name == "android_list_devices" {
        let rows = list_enriched_fleet_devices(session.privilege, false)?;
        return serde_json::to_string_pretty(&rows).map_err(|e| e.to_string());
    }

    let target_serial_owned = args
        .get("serial")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| session.default_serial.clone());
    let target_serial = target_serial_owned.as_deref();

    if tool_name == "android_control_status" {
        let serial = resolve_serial(target_serial)?;
        let st = live::get_live_control_state(&serial);
        return serde_json::to_string_pretty(&json!({
            "serial": serial,
            "mode": st.mode,
            "reason": st.reason,
            "since_epoch_ms": st.since_epoch_ms,
            "owner_pid": st.owner_pid,
            "agent_allowed": st.mode == "agent"
        }))
        .map_err(|e| e.to_string());
    }

    if tool_name == "android_set_mode" {
        let req_mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .ok_or("Missing required parameter `mode` ('headless' or 'visual')")?;
        let serial = resolve_serial(target_serial)?;
        return match req_mode {
            "visual" => {
                live::clear_user_dismissed_flag(&serial);
                session.visual_failure_backoff.remove(&serial);
                session.dismissal_notified_serials.remove(&serial);
                session.pending_dismissal_notice = None;
                let outcome = live::ensure_background_visual_deck_detailed(
                    Some(&serial),
                    session.privilege,
                    session.ui_port,
                    true,
                    Some(std::process::id()),
                    true,
                )?;
                session.ui_mode = UiMode::Visual;
                if outcome.spawned_by_caller {
                    session
                        .owned_visual_decks
                        .insert(serial.clone(), outcome.instance_id);
                }
                Ok(format!(
                    "Visual mode enabled for {} -> http://127.0.0.1:{}",
                    serial, outcome.port
                ))
            }
            "headless" => {
                session.ui_mode = UiMode::Headless;
                session.owned_visual_decks.remove(&serial);
                let _ = live::stop_background_visual_deck(Some(&serial))?;
                Ok(format!(
                    "Headless mode enabled for {} (0% video overhead; <15ms DOM bridge active)",
                    serial
                ))
            }
            other => Err(format!(
                "Invalid mode '{}': expected 'headless' or 'visual'",
                other
            )),
        };
    }

    if tool_name == "android_open" {
        let serial = resolve_serial(target_serial)?;
        check_mcp_gate(&serial, session, true)?;
        let target = args
            .get("target")
            .and_then(|v| v.as_str())
            .ok_or("Missing `target` parameter")?;
        let t0 = Instant::now();
        let out = connect::open_target_on_device(&serial, target)?;
        let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let badge = args
            .get("label")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("Open {}", target));
        send_mcp_telemetry(
            &serial,
            session.ui_mode,
            json!({
                "op": "open",
                "label": badge,
                "latency_ms": rtt_ms
            }),
        );
        return Ok(out);
    }

    if tool_name == "android_handoff" {
        let serial = resolve_serial(target_serial)?;
        let reason = args
            .get("reason")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("Human verification needed");
        let wait = args.get("wait").and_then(|v| v.as_bool()).unwrap_or(false);
        let timeout_s = args
            .get("timeout_s")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_HANDOFF_WAIT_TIMEOUT_S)
            .clamp(5, MAX_HANDOFF_WAIT_TIMEOUT_S);

        if session.ui_mode == UiMode::Visual {
            session.ensure_visual_deck_best_effort(&serial);
        }

        let resp = live::set_live_control_state(Some(&serial), None, "handoff", reason)?;
        if !has_human_delivery_channel(&resp) {
            return Err(format!(
                "Handoff gate set on {}, but no human notification channel (Visual Deck overlay or Android notification) could be reached. Switch to visual mode (`android_set_mode` with `mode='visual'`) or alert the user directly and have them run `droiddom -s {} resume`. Raw status: {}",
                serial, serial, resp
            ));
        }

        if wait {
            let delivered = serde_json::from_str::<Value>(&resp)
                .ok()
                .and_then(|v| v.get("delivered_via").cloned())
                .unwrap_or_else(|| json!([]));
            let wait_res = live::wait_for_handoff_resume(&serial, timeout_s);
            return format_handoff_wait_result(&serial, delivered, wait_res, || {
                live::get_live_control_state(&serial)
            });
        }

        return Ok(resp);
    }

    if tool_name == "android_clipboard" {
        let serial = resolve_serial(target_serial)?;
        check_mcp_gate(&serial, session, true)?;
        let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");
        return match act {
            "set" => {
                let txt = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing `text` parameter for clipboard set")?;
                adb_ops::clipboard_set(Some(&serial), session.privilege, txt)
            }
            "get" => adb_ops::clipboard_get(Some(&serial), session.privilege),
            other => Err(format!(
                "Unknown android_clipboard action '{}': expected 'get' or 'set'",
                other
            )),
        };
    }

    if tool_name == "android_app" {
        let serial = resolve_serial(target_serial)?;
        let act = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");
        let tgt = args.get("target").and_then(|v| v.as_str()).unwrap_or("");
        let scope = args
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or("third-party");

        if matches!(act, "stop" | "clear" | "install" | "uninstall") {
            check_mcp_gate(&serial, session, true)?;
        }

        return match act {
            "list" => adb_ops::app_list(
                Some(&serial),
                scope,
                if tgt.is_empty() { None } else { Some(tgt) },
            ),
            "current" => adb_ops::app_current(Some(&serial)),
            "info" => {
                if tgt.is_empty() {
                    return Err("Missing `target` package name for `info`".into());
                }
                adb_ops::app_info(Some(&serial), tgt)
            }
            "stop" => {
                if tgt.is_empty() {
                    return Err("Missing `target` package name for `stop`".into());
                }
                adb_ops::app_stop(Some(&serial), tgt)
            }
            "clear" => {
                if tgt.is_empty() {
                    return Err("Missing `target` package name for `clear`".into());
                }
                adb_ops::app_clear(Some(&serial), tgt)
            }
            "install" => {
                if tgt.is_empty() {
                    return Err("Missing `target` APK path for `install`".into());
                }
                adb_ops::app_install(Some(&serial), tgt)
            }
            "uninstall" => {
                if tgt.is_empty() {
                    return Err("Missing `target` package name for `uninstall`".into());
                }
                adb_ops::app_uninstall(Some(&serial), tgt, false)
            }
            _ => Err(format!("Unknown android_app action: {}", act)),
        };
    }

    if tool_name == "android_file" {
        let serial = resolve_serial(target_serial)?;
        let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("ls");
        let loc = args.get("local_path").and_then(|v| v.as_str());
        let rem = args.get("remote_path").and_then(|v| v.as_str());

        if matches!(act, "push" | "pull" | "rm") {
            check_mcp_gate(&serial, session, true)?;
        }

        return match act {
            "push" => adb_ops::file_push(Some(&serial), loc.ok_or("Missing local_path")?, rem),
            "pull" => adb_ops::file_pull(Some(&serial), rem.ok_or("Missing remote_path")?, loc),
            "ls" => adb_ops::file_ls(Some(&serial), rem.unwrap_or("/sdcard/Download")),
            "rm" => adb_ops::file_rm(Some(&serial), rem.ok_or("Missing remote_path")?),
            _ => Err(format!("Unknown android_file action: {}", act)),
        };
    }

    if tool_name == "android_wifi_adb" {
        let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("ip");
        let hp = args.get("host_port").and_then(|v| v.as_str());
        let code = args.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let port = match args.get("port") {
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or("Invalid `port`: expected positive integer 1..=65535")?;
                validate_port_u64(raw)?
            }
            None => 5555,
        };

        // Gate every Wi-Fi ADB mutation against active human handoff
        if matches!(act, "enable" | "ip") {
            let s = resolve_serial(target_serial)?;
            check_mcp_gate(&s, session, true)?;
            return match act {
                "enable" => adb_ops::wifi_enable_and_connect(Some(&s), port),
                "ip" => adb_ops::get_device_wifi_ip(&s),
                _ => unreachable!(),
            };
        }

        if act == "disconnect" {
            let disconnect_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            let plan = resolve_wifi_disconnect_plan(hp, target_serial, disconnect_all)?;
            return match plan {
                WifiDisconnectPlan::Target(target) => {
                    if crate::adb::validate_serial(&target).is_ok() {
                        live::enforce_live_control_gate(&target)?;
                    }
                    if let Some(s) = target_serial
                        && s != target
                        && crate::adb::validate_serial(s).is_ok()
                    {
                        live::enforce_live_control_gate(s)?;
                    }
                    adb_ops::wifi_disconnect_target(&target)
                }
                WifiDisconnectPlan::All => {
                    if let Ok(devs) = list_adb_devices_detailed(false) {
                        for d in devs {
                            if d.transport == "wifi"
                                && crate::adb::validate_serial(&d.serial).is_ok()
                            {
                                live::enforce_live_control_gate(&d.serial)?;
                            }
                        }
                    } else if let Some(s) = target_serial
                        && crate::adb::validate_serial(s).is_ok()
                    {
                        live::enforce_live_control_gate(s)?;
                    }
                    adb_ops::wifi_disconnect_all()
                }
            };
        }

        if let Some(s) = target_serial.or(hp)
            && crate::adb::validate_serial(s).is_ok()
        {
            live::enforce_live_control_gate(s)?;
        } else if let Ok(s) = resolve_serial(target_serial) {
            live::enforce_live_control_gate(&s)?;
        }

        return match act {
            "pair" => adb_ops::wifi_pair(hp.ok_or("Missing host_port")?, code),
            "connect" => adb_ops::wifi_connect(hp.ok_or("Missing host_port")?),
            _ => Err(format!("Unknown android_wifi_adb action: {}", act)),
        };
    }

    if tool_name == "android_system" {
        let serial = resolve_serial(target_serial)?;
        let act = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("prop");
        let tgt = args.get("target").and_then(|v| v.as_str());
        let lines = match args.get("lines") {
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or("Invalid `lines`: expected positive integer")?;
                usize::try_from(raw)
                    .map_err(|_| "Invalid `lines`: out of range".to_string())?
                    .clamp(1, 500)
            }
            None => 80,
        };
        let crash = args
            .get("crash_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        return match act {
            "notifications" | "quick-settings" | "collapse" => {
                check_mcp_gate(&serial, session, true)?;
                adb_ops::sys_statusbar(Some(&serial), act)
            }
            "screen_off" | "screen_on" | "rotate" => {
                let daemon_cmd = android_system_daemon_command(
                    act,
                    tgt.or_else(|| args.get("mode").and_then(|v| v.as_str())),
                )?
                .ok_or_else(|| format!("Unknown android_system action: {}", act))?;
                check_mcp_gate(&serial, session, true)?;
                let mut client = DaemonClient::connect_or_spawn(Some(&serial), session.privilege)?;
                let t0 = Instant::now();
                let resp = client.request(&daemon_cmd)?;
                check_daemon_action_ok(&resp, "mcp")?;
                let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if matches!(act, "screen_off" | "screen_on") {
                    live::emit_live_telemetry(
                        &client.serial,
                        json!({
                            "type": "display_power",
                            "off": act == "screen_off"
                        }),
                    );
                }
                let (op, label) = match act {
                    "screen_off" => ("screen_power", "MCP Screen Off".to_string()),
                    "screen_on" => ("screen_power", "MCP Screen On".to_string()),
                    _ => (
                        "rotate",
                        format!(
                            "MCP Rotate {}",
                            daemon_cmd.split('\t').nth(1).unwrap_or("toggle")
                        ),
                    ),
                };
                send_mcp_telemetry(
                    &client.serial,
                    session.ui_mode,
                    json!({
                        "op": op,
                        "label": label,
                        "latency_ms": rtt_ms
                    }),
                );
                Ok(resp)
            }
            "logcat" => adb_ops::sys_logcat(Some(&serial), lines, crash, tgt),
            "prop" => adb_ops::sys_prop(Some(&serial), tgt),
            "shell" => {
                check_mcp_gate(&serial, session, true)?;
                adb_ops::sys_shell(
                    Some(&serial),
                    tgt.ok_or("Missing shell command in `target`")?,
                )
            }
            _ => Err(format!("Unknown android_system action: {}", act)),
        };
    }

    if tool_name == "android_webview_eval" {
        let mut client = DaemonClient::connect_or_spawn(target_serial, session.privilege)?;
        check_mcp_gate(&client.serial, session, true)?;
        let _ = client.ping();
        let socket = args
            .get("socket")
            .and_then(|v| v.as_str())
            .ok_or("Missing socket")?;
        let page_idx = match args.get("page_index") {
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or("Invalid `page_index`: expected non-negative integer")?;
                usize::try_from(raw).map_err(|_| "page_index out of range".to_string())?
            }
            None => 0,
        };
        let expr = args
            .get("expression")
            .and_then(|v| v.as_str())
            .ok_or("Missing expression")?;
        let val = cdp::evaluate_in_webview(&client.serial, socket, page_idx, expr)?;
        return serde_json::to_string_pretty(&val).map_err(|e| e.to_string());
    }

    let mut client = DaemonClient::connect_or_spawn(target_serial, session.privilege)?;
    let cache_file = state_cache_path_for_scope(&client.serial, "mcp");

    match tool_name {
        "android_wake" => {
            check_mcp_gate(&client.serial, session, true)?;
            let res = client.request("wake")?;
            check_daemon_action_ok(&res, "mcp")?;
            Ok(res)
        }
        "android_snapshot" => {
            check_mcp_gate(&client.serial, session, false)?;
            let t0 = Instant::now();
            let disp_arg = match args.get("display_id") {
                Some(v) => {
                    let raw = v.as_i64().ok_or("Invalid `display_id`: expected integer")?;
                    i32::try_from(raw)
                        .map_err(|_| "display_id out of i32 range".to_string())?
                        .to_string()
                }
                None => "-1".into(),
            };
            let req_wake = args
                .get("wake_if_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            // Never wake/dismiss keyguard implicitly while human handoff is active
            let allow_wake =
                req_wake && live::get_live_control_state(&client.serial).mode == "agent";
            let wake_flag = if allow_wake { "1" } else { "0" };
            let cmd = format!("snapshot\t{}\t{}", disp_arg, wake_flag);
            let raw_json = client.request(&cmd)?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            check_daemon_action_ok(&raw_json, "mcp")?;
            let snap: RawSnapshot =
                serde_json::from_str(&raw_json).map_err(|e| format!("Parse error: {}", e))?;

            let mut cdp_atts = Vec::new();
            if args.get("cdp").and_then(|v| v.as_bool()).unwrap_or(false) {
                for ep in &snap.webview_endpoints {
                    if let Ok((page, items)) =
                        cdp::extract_interactive_dom(&client.serial, &ep.socket, 0)
                    {
                        cdp_atts.push(CdpAttachment {
                            socket: ep.socket.clone(),
                            pkg: ep.pkg.clone(),
                            page,
                            items,
                        });
                    }
                }
            }

            let compiled = compile_semantic_dom(&client.serial, &snap, &cdp_atts, false);
            send_mcp_telemetry(
                &client.serial,
                session.ui_mode,
                json!({
                    "op": "snapshot",
                    "latency_ms": rtt_ms,
                    "refs_count": compiled.state.elements.len(),
                    "screenW": snap.screen_w,
                    "screenH": snap.screen_h,
                    "rotation": snap.rotation,
                    "epoch": snap.epoch,
                    "label": format!("MCP Snapshot ({} @refs)", compiled.state.elements.len())
                }),
            );

            let diff_requested = args.get("diff").and_then(|v| v.as_bool()).unwrap_or(false);
            let out_text = if diff_requested
                && cache_file.exists()
                && let Ok(prev_str) = fs::read_to_string(&cache_file)
                && let Ok(prev_state) = serde_json::from_str::<PersistedSessionState>(&prev_str)
            {
                let diff_raw =
                    compute_diff(&prev_state.compact_lines, &compiled.state.compact_lines);
                rewrite_diff_hint_for_mcp(&diff_raw)
            } else {
                compiled.compact_text.clone()
            };

            if let Ok(serialized) = serde_json::to_string(&compiled.state) {
                let _ = atomic_write_file(&cache_file, serialized.as_bytes());
            }
            Ok(out_text)
        }
        "android_click" => {
            check_mcp_gate(&client.serial, session, true)?;
            let ref_id = parse_flexible_ref(args.get("ref_id"))?;
            let long_press = args
                .get("long_press")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let state = load_state(&cache_file)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@ref {} not found; call android_snapshot first", ref_id))?;

            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Click @{}", ref_id));

            let t0 = Instant::now();
            let res = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                let raw = cdp::click_css_selector_in_target(
                    &client.serial,
                    sock,
                    el.target_id.as_deref(),
                    sel,
                )?;
                check_cdp_action_ok(&raw)?
            } else {
                let op = if long_press {
                    "long_click_node"
                } else {
                    "click_node"
                };
                let cmd = if state.snapshot_epoch > 0 {
                    format!("{}\t{}\t{}", op, el.raw_id, state.snapshot_epoch)
                } else {
                    format!("{}\t{}", op, el.raw_id)
                };
                let raw = client.request(&cmd)?;
                check_daemon_action_ok(&raw, "mcp")?;
                raw
            };
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            send_mcp_telemetry(
                &client.serial,
                session.ui_mode,
                json!({
                    "op": if long_press { "long_click" } else { "click" },
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            Ok(res)
        }
        "android_type" => {
            check_mcp_gate(&client.serial, session, true)?;
            let ref_id = parse_flexible_ref(args.get("ref_id"))?;
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or("Missing required parameter `text`")?;
            let clear = args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
            let submit = args
                .get("submit")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let state = load_state(&cache_file)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@ref {} not found; call android_snapshot first", ref_id))?;

            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Type -> @{}", ref_id));

            let t0 = Instant::now();
            let res = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                if clear && !text.is_empty() {
                    let clr = cdp::fill_css_selector_in_target(
                        &client.serial,
                        sock,
                        el.target_id.as_deref(),
                        sel,
                        "",
                    )?;
                    check_cdp_action_ok(&clr)?;
                }
                let raw = cdp::fill_css_selector_in_target(
                    &client.serial,
                    sock,
                    el.target_id.as_deref(),
                    sel,
                    text,
                )?;
                check_cdp_action_ok(&raw)?
            } else {
                if clear && !text.is_empty() {
                    let clr_cmd = if state.snapshot_epoch > 0 {
                        format!("set_text\t{}\t\t{}", el.raw_id, state.snapshot_epoch)
                    } else {
                        format!("set_text\t{}\t", el.raw_id)
                    };
                    let clr_raw = client.request(&clr_cmd)?;
                    check_daemon_action_ok(&clr_raw, "mcp")?;
                }
                let b64 = adb_ops::base64_encode(text.as_bytes());
                let cmd = if state.snapshot_epoch > 0 {
                    format!("set_text\t{}\t{}\t{}", el.raw_id, b64, state.snapshot_epoch)
                } else {
                    format!("set_text\t{}\t{}", el.raw_id, b64)
                };
                let raw = client.request(&cmd)?;
                check_daemon_action_ok(&raw, "mcp")?;
                raw
            };

            if submit {
                let sub_raw = client.request("key\t66")?;
                check_daemon_action_ok(&sub_raw, "mcp")?;
            }
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            send_mcp_telemetry(
                &client.serial,
                session.ui_mode,
                json!({
                    "op": "type",
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            Ok(res)
        }
        "android_scroll" => {
            check_mcp_gate(&client.serial, session, true)?;
            let ref_id = parse_flexible_ref(args.get("ref_id"))?;
            let raw_dir = args
                .get("direction")
                .and_then(|v| v.as_str())
                .unwrap_or("down");
            let dir = validate_scroll_direction(raw_dir)?;
            let state = load_state(&cache_file)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@ref {} not found; call android_snapshot first", ref_id))?;

            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Scroll {} @{}", dir, ref_id));

            let t0 = Instant::now();
            let cmd = if state.snapshot_epoch > 0 {
                format!(
                    "scroll_node\t{}\t{}\t{}",
                    el.raw_id, dir, state.snapshot_epoch
                )
            } else {
                format!("scroll_node\t{}\t{}", el.raw_id, dir)
            };
            let res = client.request(&cmd)?;
            check_daemon_action_ok(&res, "mcp")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            send_mcp_telemetry(
                &client.serial,
                session.ui_mode,
                json!({
                    "op": "scroll",
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            Ok(res)
        }
        "android_tap" => {
            check_mcp_gate(&client.serial, session, true)?;
            let x = args.get("x").and_then(|v| v.as_f64()).ok_or("Missing x")? as f32;
            let y = args.get("y").and_then(|v| v.as_f64()).ok_or("Missing y")? as f32;
            if !x.is_finite() || !y.is_finite() {
                return Err("Coordinates x and y must be finite numbers".into());
            }
            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Tap ({:.0}, {:.0})", x, y));
            let t0 = Instant::now();
            let res = client.request(&format!("tap\t{}\t{}", x, y))?;
            check_daemon_action_ok(&res, "mcp")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            send_mcp_telemetry(
                &client.serial,
                session.ui_mode,
                json!({
                    "op": "tap",
                    "x": x.round() as i32,
                    "y": y.round() as i32,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            Ok(res)
        }
        "android_swipe" => {
            check_mcp_gate(&client.serial, session, true)?;
            let x1 = args
                .get("x1")
                .and_then(|v| v.as_f64())
                .ok_or("Missing x1")? as f32;
            let y1 = args
                .get("y1")
                .and_then(|v| v.as_f64())
                .ok_or("Missing y1")? as f32;
            let x2 = args
                .get("x2")
                .and_then(|v| v.as_f64())
                .ok_or("Missing x2")? as f32;
            let y2 = args
                .get("y2")
                .and_then(|v| v.as_f64())
                .ok_or("Missing y2")? as f32;
            if ![x1, y1, x2, y2].iter().all(|v| v.is_finite()) {
                return Err("Swipe coordinates must be finite numbers".into());
            }
            let dur = args
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(260)
                .clamp(30, 5000);
            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    format!("MCP Swipe ({:.0},{:.0})->({:.0},{:.0})", x1, y1, x2, y2)
                });
            let t0 = Instant::now();
            let cmd = format!("swipe\t{}\t{}\t{}\t{}\t{}", x1, y1, x2, y2, dur);
            let res = client.request_with_timeout(&cmd, dur.saturating_add(5000))?;
            check_daemon_action_ok(&res, "mcp")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            send_mcp_telemetry(
                &client.serial,
                session.ui_mode,
                json!({
                    "op": "swipe",
                    "x": x2.round() as i32,
                    "y": y2.round() as i32,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            Ok(res)
        }
        "android_key" => {
            check_mcp_gate(&client.serial, session, true)?;
            let keycode = parse_mcp_keycode(args.get("keycode"))?;
            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Key {}", keycode));
            let t0 = Instant::now();
            let res = client.request(&format!("key\t{}", keycode))?;
            check_daemon_action_ok(&res, "mcp")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            send_mcp_telemetry(
                &client.serial,
                session.ui_mode,
                json!({
                    "op": "key",
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            Ok(res)
        }
        _ => Err(format!("Unknown tool: {}", tool_name)),
    }
}

fn format_handoff_wait_result<F>(
    serial: &str,
    delivered_via: Value,
    wait_res: Result<live::ControlState, String>,
    current_state: F,
) -> Result<String, String>
where
    F: FnOnce() -> live::ControlState,
{
    match wait_res {
        Ok(resumed) => serde_json::to_string_pretty(&json!({
            "ok": true,
            "serial": serial,
            "resumed": true,
            "still_waiting": false,
            "mode": resumed.mode,
            "reason": resumed.reason,
            "since_epoch_ms": resumed.since_epoch_ms,
            "delivered_via": delivered_via
        }))
        .map_err(|e| e.to_string()),
        Err(err) => {
            if err.contains("[DROID_HANDOFF_TIMEOUT]")
                || err.to_ascii_lowercase().contains("timeout")
            {
                let st = current_state();
                if st.mode == "agent" {
                    return serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "serial": serial,
                        "resumed": true,
                        "still_waiting": false,
                        "mode": st.mode,
                        "reason": st.reason,
                        "since_epoch_ms": st.since_epoch_ms,
                        "delivered_via": delivered_via
                    }))
                    .map_err(|e| e.to_string());
                }
                return serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "serial": serial,
                    "resumed": false,
                    "still_waiting": true,
                    "mode": st.mode,
                    "reason": st.reason,
                    "since_epoch_ms": st.since_epoch_ms,
                    "delivered_via": delivered_via,
                    "hint": "Human has not resumed yet. Call android_handoff(wait=true) or android_control_status to continue waiting, or ask user to click Resume / run droiddom resume."
                }))
                .map_err(|e| e.to_string());
            }
            Err(err)
        }
    }
}

fn rewrite_diff_hint_for_mcp(diff_text: &str) -> String {
    diff_text
        .replace(
            "capture a fresh snapshot before clicking older @refs",
            "call `android_snapshot` (without `diff`) before clicking older @refs",
        )
        .replace("run full `snapshot`", "call `android_snapshot`")
}

fn load_state(path: &std::path::Path) -> Result<PersistedSessionState, String> {
    let data = fs::read_to_string(path)
        .map_err(|_| "No cached snapshot found. Call android_snapshot first.".to_string())?;
    serde_json::from_str(&data).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_validate_scroll_direction() {
        assert_eq!(validate_scroll_direction("down").unwrap(), "down");
        assert_eq!(validate_scroll_direction("UP").unwrap(), "up");
        assert_eq!(validate_scroll_direction(" left ").unwrap(), "left");
        assert_eq!(validate_scroll_direction("right").unwrap(), "right");
        assert_eq!(validate_scroll_direction("forward").unwrap(), "forward");
        assert_eq!(validate_scroll_direction("backward").unwrap(), "backward");
        assert!(validate_scroll_direction("backwards").is_err());
        assert!(validate_scroll_direction("diagonal").is_err());
        assert!(validate_scroll_direction("").is_err());
    }

    #[test]
    fn test_parse_android_keycode() {
        assert_eq!(parse_android_keycode_str("enter").unwrap(), 66);
        assert_eq!(parse_android_keycode_str("BACK").unwrap(), 4);
        assert_eq!(parse_android_keycode_str("home").unwrap(), 3);
        assert_eq!(parse_android_keycode_str("recents").unwrap(), 187);
        assert_eq!(parse_android_keycode_str("del").unwrap(), 67);
        assert_eq!(parse_android_keycode_str("esc").unwrap(), 111);
        assert_eq!(parse_android_keycode_str("tab").unwrap(), 61);
        assert_eq!(parse_android_keycode_str("space").unwrap(), 62);
        assert_eq!(parse_android_keycode_str("up").unwrap(), 19);
        assert_eq!(parse_android_keycode_str("down").unwrap(), 20);
        assert_eq!(parse_android_keycode_str("left").unwrap(), 21);
        assert_eq!(parse_android_keycode_str("right").unwrap(), 22);
        assert_eq!(parse_android_keycode_str("66").unwrap(), 66);
        assert!(parse_android_keycode_str("not_a_key").is_err());
        assert!(parse_android_keycode_str("-5").is_err());

        assert_eq!(parse_mcp_keycode(Some(&json!(4))).unwrap(), 4);
        assert_eq!(parse_mcp_keycode(Some(&json!("enter"))).unwrap(), 66);
        assert!(parse_mcp_keycode(Some(&json!(99999))).is_err());
        assert!(parse_mcp_keycode(None).is_err());
    }

    #[test]
    fn test_validate_port_u64() {
        assert_eq!(validate_port_u64(5555).unwrap(), 5555);
        assert_eq!(validate_port_u64(65535).unwrap(), 65535);
        assert!(validate_port_u64(0).is_err());
        assert!(validate_port_u64(70000).is_err());
    }

    #[test]
    fn test_rpc_framing_errors_and_cap() {
        // Malformed newline JSON -> ParseError (does NOT silently drop or exit)
        let mut cur = Cursor::new(b"{bad json\n".to_vec());
        match read_rpc_message(&mut cur).unwrap() {
            RpcReadEvent::ParseError(RpcFraming::Newline, _) => {}
            other => panic!("expected ParseError, got {:?}", other),
        }

        // Oversized Content-Length -> OversizedFrame (capped at 16 MiB)
        let oversized = format!("Content-Length: {}\r\n\r\n", MAX_RPC_CONTENT_LENGTH + 1);
        let mut cur2 = Cursor::new(oversized.into_bytes());
        match read_rpc_message(&mut cur2).unwrap() {
            RpcReadEvent::OversizedFrame(RpcFraming::ContentLength, _) => {}
            other => panic!("expected OversizedFrame, got {:?}", other),
        }

        // Invalid Content-Length header -> InvalidRequest
        let mut cur3 = Cursor::new(b"Content-Length: not-a-number\r\n\r\n".to_vec());
        match read_rpc_message(&mut cur3).unwrap() {
            RpcReadEvent::InvalidRequest(RpcFraming::ContentLength, _) => {}
            other => panic!("expected InvalidRequest, got {:?}", other),
        }

        // Valid Content-Length JSON
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let mut cur4 = Cursor::new(frame.into_bytes());
        match read_rpc_message(&mut cur4).unwrap() {
            RpcReadEvent::Message(v, RpcFraming::ContentLength) => {
                assert_eq!(v["method"], "ping");
            }
            other => panic!("expected Message, got {:?}", other),
        }
    }

    #[test]
    fn test_jsonrpc_null_id_unknown_tool_and_empty_batch() {
        let mut session = McpSession::new(None, PrivilegeMode::Auto, UiMode::Headless, 0);

        // Notification (no `id` field) -> None
        let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(process_rpc_payload(&mut session, &notif).is_none());

        // Explicit `"id": null` is NOT a notification -> returns response with id=null
        let null_id_req = json!({"jsonrpc": "2.0", "id": null, "method": "ping"});
        let resp = process_rpc_payload(&mut session, &null_id_req).unwrap();
        assert_eq!(resp["id"], Value::Null);
        assert!(resp.get("result").is_some());

        // Unknown tool -> JSON-RPC -32602
        let unknown_tool = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "android_does_not_exist", "arguments": {} }
        });
        let resp2 = process_rpc_payload(&mut session, &unknown_tool).unwrap();
        assert_eq!(resp2["error"]["code"], -32602);

        // Empty batch -> JSON-RPC -32600
        let empty_batch = json!([]);
        let resp3 = process_rpc_payload(&mut session, &empty_batch).unwrap();
        assert_eq!(resp3["error"]["code"], -32600);
    }

    #[test]
    fn test_handoff_delivery_detection() {
        assert!(!has_human_delivery_channel(
            r#"{"ok":true,"delivered_via":["none"]}"#
        ));
        assert!(!has_human_delivery_channel(
            r#"{"ok":true,"delivered_via":[]}"#
        ));
        assert!(!has_human_delivery_channel(
            r#"{"ok":true,"headless_gate":true}"#
        ));
        assert!(has_human_delivery_channel(
            r#"{"ok":true,"delivered_via":["overlay"]}"#
        ));
        assert!(has_human_delivery_channel(
            r#"{"ok":true,"delivered_via":["android_notification"]}"#
        ));
    }

    #[test]
    fn test_check_daemon_stale_ref_message() {
        let stale = r#"{"ok":false,"err":"STALE_REF","expectedEpoch":5,"gotEpoch":4}"#;
        let err = check_daemon_action_ok(stale, "mcp").unwrap_err();
        assert!(err.contains("STALE_REF"));
        assert!(err.contains("android_snapshot"));
    }

    #[test]
    fn test_handoff_wait_timeout_returns_non_error_still_waiting() {
        let still_waiting_raw = format_handoff_wait_result(
            "SER123",
            json!(["overlay", "android_notification"]),
            Err(
                "[DROID_HANDOFF_TIMEOUT] Device 'SER123' remained in `handoff` mode after 45s"
                    .into(),
            ),
            || live::ControlState {
                mode: "handoff".into(),
                reason: "Solve CAPTCHA".into(),
                since_epoch_ms: 1700000000000,
                owner_pid: 0,
            },
        )
        .expect("timeout while still in handoff must be a non-error JSON payload");
        let parsed: Value = serde_json::from_str(&still_waiting_raw).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["resumed"], false);
        assert_eq!(parsed["still_waiting"], true);
        assert_eq!(parsed["mode"], "handoff");
        assert!(
            parsed["hint"]
                .as_str()
                .unwrap_or("")
                .contains("android_handoff")
        );

        let resumed_raw = format_handoff_wait_result(
            "SER123",
            json!(["overlay"]),
            Ok(live::ControlState {
                mode: "agent".into(),
                reason: "Resumed".into(),
                since_epoch_ms: 0,
                owner_pid: 0,
            }),
            || unreachable!("should not query current_state when already resumed"),
        )
        .unwrap();
        let parsed2: Value = serde_json::from_str(&resumed_raw).unwrap();
        assert_eq!(parsed2["ok"], true);
        assert_eq!(parsed2["resumed"], true);
        assert_eq!(parsed2["still_waiting"], false);

        let fatal = format_handoff_wait_result(
            "SER123",
            json!(["overlay"]),
            Err("Invalid ADB serial".into()),
            || unreachable!(),
        );
        assert!(fatal.is_err());
    }

    #[test]
    fn test_rewrite_diff_hint_matches_compiler_output() {
        let prev = vec![
            "@1 [btn:click] \"Continue\" (540,1200)".to_string(),
            "@2 [btn:click] \"Cancel\" (540,1400)".to_string(),
        ];
        let curr = vec![
            "@1 [text] \"Banner\" (540,200)".to_string(),
            "@2 [btn:click] \"Continue\" (540,1200)".to_string(),
            "@3 [btn:click] \"Cancel\" (540,1400)".to_string(),
        ];
        let diff = compute_diff(&prev, &curr);
        assert!(
            diff.contains("capture a fresh snapshot before clicking older @refs"),
            "unexpected compiler diff text: {}",
            diff
        );
        let rewritten = rewrite_diff_hint_for_mcp(&diff);
        assert!(rewritten.contains("call `android_snapshot` (without `diff`)"));
        assert!(!rewritten.contains("capture a fresh snapshot before clicking older @refs"));
    }

    #[test]
    fn test_dismissal_notice_emitted_once_per_serial_and_handoff_default_timeout() {
        let mut session = McpSession::new(None, PrivilegeMode::Auto, UiMode::Visual, 0);
        session.record_dismissal_notice_once("SER1");
        let first = session.take_pending_dismissal_notice();
        assert!(first.as_deref().unwrap_or("").contains("android_set_mode"));
        session.record_dismissal_notice_once("SER1");
        assert!(session.take_pending_dismissal_notice().is_none());

        let tools = mcp_tool_definitions();
        let handoff = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "android_handoff")
            .unwrap();
        assert_eq!(
            handoff["inputSchema"]["properties"]["timeout_s"]["default"],
            45
        );
        assert_eq!(
            handoff["inputSchema"]["properties"]["timeout_s"]["maximum"],
            300
        );
    }

    #[test]
    fn test_screen_power_and_rotate_validation_and_commands() {
        assert_eq!(validate_screen_power_mode("off").unwrap(), "off");
        assert_eq!(validate_screen_power_mode(" ON ").unwrap(), "on");
        assert!(validate_screen_power_mode("sleep").is_err());
        assert!(validate_screen_power_mode("").is_err());

        for mode in ["toggle", "0", "90", "180", "270", "auto"] {
            assert_eq!(validate_rotate_mode(mode).unwrap(), mode);
        }
        assert_eq!(validate_rotate_mode(" AUTO ").unwrap(), "auto");
        assert!(validate_rotate_mode("45").is_err());
        assert!(validate_rotate_mode("360").is_err());
        assert!(validate_rotate_mode("").is_err());

        assert_eq!(
            android_system_daemon_command("screen_off", None).unwrap(),
            Some("screen_power\toff".to_string())
        );
        assert_eq!(
            android_system_daemon_command("screen_on", None).unwrap(),
            Some("screen_power\ton".to_string())
        );
        assert_eq!(
            android_system_daemon_command("rotate", None).unwrap(),
            Some("rotate\ttoggle".to_string())
        );
        assert_eq!(
            android_system_daemon_command("rotate", Some("90")).unwrap(),
            Some("rotate\t90".to_string())
        );
        assert_eq!(
            android_system_daemon_command("rotate", Some("auto")).unwrap(),
            Some("rotate\tauto".to_string())
        );
        assert!(android_system_daemon_command("rotate", Some("45")).is_err());
        assert_eq!(
            android_system_daemon_command("prop", Some("ro.product.model")).unwrap(),
            None
        );
    }

    #[test]
    fn test_android_system_schema_and_rotate_error_via_rpc() {
        let tools = mcp_tool_definitions();
        let arr = tools.as_array().unwrap();
        assert_eq!(arr.len(), 20, "MCP tool count must remain compact at 20");

        let sys_tool = arr.iter().find(|t| t["name"] == "android_system").unwrap();
        let actions: Vec<&str> = sys_tool["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(actions.contains(&"screen_off"));
        assert!(actions.contains(&"screen_on"));
        assert!(actions.contains(&"rotate"));

        let mut session = McpSession::new(None, PrivilegeMode::Auto, UiMode::Headless, 0);
        let bad_rotate_req = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {
                "name": "android_system",
                "arguments": {
                    "serial": "FAKE_SERIAL_01",
                    "action": "rotate",
                    "target": "45"
                }
            }
        });
        let resp = process_rpc_payload(&mut session, &bad_rotate_req).unwrap();
        assert_eq!(resp["result"]["isError"], true);
        let err_text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            err_text.contains("Invalid rotate mode"),
            "unexpected error text: {}",
            err_text
        );
    }

    #[test]
    fn test_merge_fleet_with_adb_details_preserves_transport_and_offline_devices() {
        let fleet_rows = vec![
            fleet::FleetDeviceRow {
                serial: "7582f0ad".into(),
                ok: true,
                model: "Xiaomi 25102RKBEC".into(),
                android_sdk: "Android 17 (API 37)".into(),
                rom: "HyperOS".into(),
                privilege: "adb-root (uid=0)".into(),
                screen: "1200x2608".into(),
                warm_rtt_ms: 0.9,
                webview_sockets: 1,
                note: "Ready".into(),
            },
            fleet::FleetDeviceRow {
                serial: "192.168.1.50:5555".into(),
                ok: false,
                model: "-".into(),
                android_sdk: "Android 16 (API 36)".into(),
                rom: "-".into(),
                privilege: "shell (uid=2000)".into(),
                screen: "-".into(),
                warm_rtt_ms: 0.0,
                webview_sockets: 0,
                note: "ERROR: timeout".into(),
            },
        ];

        let adb_details = vec![
            AdbDeviceInfo {
                serial: "7582f0ad".into(),
                state: "device".into(),
                transport: "usb".into(),
                model: "25102RKBEC".into(),
                product: "mi_flagship".into(),
                android_version: "17".into(),
                hw_serial: "7582f0ad".into(),
            },
            AdbDeviceInfo {
                serial: "192.168.1.50:5555".into(),
                state: "device".into(),
                transport: "wifi".into(),
                model: "PLQ110".into(),
                product: "op15".into(),
                android_version: String::new(),
                hw_serial: "HW_OP15".into(),
            },
            AdbDeviceInfo {
                serial: "OFFLINE_01".into(),
                state: "unauthorized".into(),
                transport: "usb".into(),
                model: String::new(),
                product: String::new(),
                android_version: String::new(),
                hw_serial: String::new(),
            },
        ];

        let merged = merge_fleet_with_adb_details(fleet_rows, adb_details);
        assert_eq!(merged.len(), 3);

        assert_eq!(merged[0].serial, "7582f0ad");
        assert_eq!(merged[0].transport, "usb");
        assert_eq!(merged[0].state, "device");
        assert_eq!(merged[0].model, "Xiaomi 25102RKBEC");
        assert_eq!(merged[0].android_version, "17");
        assert_eq!(merged[0].hw_serial, "7582f0ad");
        assert!(merged[0].ok);

        assert_eq!(merged[1].serial, "192.168.1.50:5555");
        assert_eq!(merged[1].transport, "wifi");
        assert_eq!(merged[1].state, "device");
        assert_eq!(merged[1].model, "PLQ110");
        assert_eq!(merged[1].android_version, "16");
        assert_eq!(merged[1].hw_serial, "HW_OP15");
        assert!(!merged[1].ok);

        assert_eq!(merged[2].serial, "OFFLINE_01");
        assert_eq!(merged[2].transport, "usb");
        assert_eq!(merged[2].state, "unauthorized");
        assert_eq!(merged[2].model, "-");
        assert!(!merged[2].ok);
        assert!(merged[2].note.contains("unauthorized"));
    }

    #[test]
    fn test_wifi_disconnect_plan_and_rpc_safety() {
        assert!(is_wireless_serial("192.168.1.50:5555"));
        assert!(is_wireless_serial("[::1]:5555"));
        assert!(is_wireless_serial(
            "adb-7582f0ad-abc123._adb-tls-connect._tcp"
        ));
        assert!(!is_wireless_serial("7582f0ad"));

        assert_eq!(
            resolve_wifi_disconnect_plan(Some("192.168.1.50:5555"), Some("7582f0ad"), false)
                .unwrap(),
            WifiDisconnectPlan::Target("192.168.1.50:5555".into())
        );
        assert_eq!(
            resolve_wifi_disconnect_plan(None, Some("192.168.1.50:5555"), false).unwrap(),
            WifiDisconnectPlan::Target("192.168.1.50:5555".into())
        );
        assert_eq!(
            resolve_wifi_disconnect_plan(
                None,
                Some("adb-7582f0ad-abc123._adb-tls-connect._tcp"),
                false
            )
            .unwrap(),
            WifiDisconnectPlan::Target("adb-7582f0ad-abc123._adb-tls-connect._tcp".into())
        );
        assert_eq!(
            resolve_wifi_disconnect_plan(None, None, true).unwrap(),
            WifiDisconnectPlan::All
        );
        assert!(resolve_wifi_disconnect_plan(None, Some("7582f0ad"), false).is_err());
        assert!(resolve_wifi_disconnect_plan(None, None, false).is_err());
        assert!(resolve_wifi_disconnect_plan(Some("192.168.1.50:5555"), None, true).is_err());

        let tools = mcp_tool_definitions();
        let wifi_tool = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "android_wifi_adb")
            .unwrap();
        assert_eq!(
            wifi_tool["inputSchema"]["properties"]["all"]["type"],
            "boolean"
        );

        let mut session = McpSession::new(None, PrivilegeMode::Auto, UiMode::Headless, 0);
        let implicit_all = json!({
            "jsonrpc": "2.0",
            "id": 70,
            "method": "tools/call",
            "params": {
                "name": "android_wifi_adb",
                "arguments": { "action": "disconnect" }
            }
        });
        let resp = process_rpc_payload(&mut session, &implicit_all).unwrap();
        assert_eq!(resp["result"]["isError"], true);

        let usb_serial_disc = json!({
            "jsonrpc": "2.0",
            "id": 71,
            "method": "tools/call",
            "params": {
                "name": "android_wifi_adb",
                "arguments": { "action": "disconnect", "serial": "7582f0ad" }
            }
        });
        let resp2 = process_rpc_payload(&mut session, &usb_serial_disc).unwrap();
        assert_eq!(resp2["result"]["isError"], true);
    }
}
