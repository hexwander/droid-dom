use crate::adb::{
    DaemonClient, PrivilegeMode, ensure_video_forward_port, resolve_serial, state_cache_path,
};
use crate::cdp;
use crate::compiler::{PersistedSessionState, RawSnapshot, compile_semantic_dom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum UiMode {
    /// Zero-UI headless unless a Live Deck session is already open
    Auto,
    /// Strict zero-UI headless mode (skips all UI telemetry & video streaming; pure sub-10ms speed)
    Headless,
    /// Visual mode: auto-launches the detached 60fps desktop overlay if not already open
    Visual,
}

pub const DEFAULT_LIVE_UI_PORT: u16 = 27980;
const LIVE_DECK_HTML: &str = include_str!("live_deck.html");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlState {
    pub mode: String, // "agent" | "user" | "handoff"
    pub reason: String,
}

struct LiveHub {
    serial: String,
    privilege: PrivilegeMode,
    control: Mutex<ControlState>,
    ws_clients: Mutex<Vec<Arc<Mutex<TcpStream>>>>,
    overlay_proxy:
        Arc<Mutex<Option<tao::event_loop::EventLoopProxy<crate::overlay_win::OverlayCmd>>>>,
}

impl LiveHub {
    fn broadcast_text(&self, payload: &str) {
        let frame = encode_ws_frame(0x81, payload.as_bytes());
        let mut guard = self.ws_clients.lock().unwrap();
        guard.retain(|client_arc| {
            if let Ok(mut sock) = client_arc.lock() {
                sock.write_all(&frame).and_then(|_| sock.flush()).is_ok()
            } else {
                false
            }
        });
    }
}

pub fn live_port_discovery_file(serial: &str) -> PathBuf {
    let safe: String = serial
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    env::temp_dir().join(format!("droiddom_live_{}.port", safe))
}

pub fn control_gate_file(serial: &str) -> PathBuf {
    let safe: String = serial
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    env::temp_dir().join(format!("droiddom_gate_{}.json", safe))
}

fn persist_control_gate(serial: &str, mode: &str, reason: &str) {
    let gate_path = control_gate_file(serial);
    if mode == "agent" {
        let _ = fs::remove_file(gate_path);
    } else {
        let payload = json!({ "mode": mode, "reason": reason }).to_string();
        let _ = fs::write(gate_path, payload);
    }
}

fn resolve_active_live_port(serial: &str) -> Option<u16> {
    if let Ok(env_p) = env::var("DROIDDOM_LIVE_PORT")
        && let Ok(p) = env_p.trim().parse::<u16>()
    {
        return Some(p);
    }
    let marker = live_port_discovery_file(serial);
    if let Ok(txt) = fs::read_to_string(marker)
        && let Ok(p) = txt.trim().parse::<u16>()
    {
        return Some(p);
    }
    None
}

/// Checks if human takeover (`user`) or `handoff` is active (via persisted host gate or `droiddom live`).
/// Works seamlessly in BOTH `Headless` and `Visual` modes (<0.02ms overhead when in `agent` mode).
pub fn enforce_live_control_gate(serial: &str) -> Result<(), String> {
    // 1. Check persisted host gate file first (survives headless mode & sandboxed agent shell turns!)
    let gate_path = control_gate_file(serial);
    if let Ok(raw) = fs::read_to_string(&gate_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        let mode = val.get("mode").and_then(|m| m.as_str()).unwrap_or("agent");
        let reason = val.get("reason").and_then(|r| r.as_str()).unwrap_or("");
        if mode == "user" || mode == "handoff" {
            return Err(format!(
                "[DROID_USER_IN_CONTROL] Device is currently in `{}` mode ({}). Wait for the human to finish and click 'Resume' (or run `droiddom resume`).",
                mode,
                if reason.is_empty() {
                    "human control active"
                } else {
                    reason
                }
            ));
        }
    }

    // 2. Also verify live HTTP hub if running
    let Some(port) = resolve_active_live_port(serial) else {
        return Ok(());
    };
    let Ok(resp) = tiny_http_get(port, "/api/control-gate", 35) else {
        return Ok(());
    };
    let Ok(val) = serde_json::from_str::<Value>(&resp) else {
        return Ok(());
    };
    let mode = val.get("mode").and_then(|m| m.as_str()).unwrap_or("agent");
    let reason = val.get("reason").and_then(|r| r.as_str()).unwrap_or("");
    if mode == "user" || mode == "handoff" {
        return Err(format!(
            "[DROID_USER_IN_CONTROL] Live Deck is currently in `{}` mode ({}). Wait for the human to finish and click 'Resume' (or run `droiddom resume`).",
            mode,
            if reason.is_empty() {
                "human control active"
            } else {
                reason
            }
        ));
    }
    Ok(())
}

/// Emits real-time cursor/laser/action telemetry to `droiddom live` if active.
pub fn emit_live_telemetry(serial: &str, event: Value) {
    let Some(port) = resolve_active_live_port(serial) else {
        return;
    };
    let body = event.to_string();
    let _ = tiny_http_post(port, "/api/telemetry", &body, 40);
}

/// Explicitly sets control state (`agent` | `user` | `handoff`) from CLI or MCP (works in Headless & Visual!).
pub fn set_live_control_state(
    serial_opt: Option<&str>,
    ui_port_override: Option<u16>,
    mode: &str,
    reason: &str,
) -> Result<String, String> {
    let resolved_serial = resolve_serial(serial_opt).ok();
    if let Some(ref s) = resolved_serial {
        persist_control_gate(s, mode, reason);
    }

    let port = if let Some(p) = ui_port_override {
        p
    } else if let Some(ref serial) = resolved_serial {
        resolve_active_live_port(serial).unwrap_or(DEFAULT_LIVE_UI_PORT)
    } else {
        DEFAULT_LIVE_UI_PORT
    };

    let body = json!({
        "mode": mode,
        "reason": reason
    })
    .to_string();

    if let Ok(live_resp) = tiny_http_post(port, "/api/control", &body, 250) {
        Ok(live_resp)
    } else {
        Ok(
            json!({ "ok": true, "mode": mode, "reason": reason, "headless_gate": true })
                .to_string(),
        )
    }
}

/// Ensures a detached background `droiddom live` hub is running for `Visual` mode.
pub fn ensure_background_visual_deck(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    ui_port: u16,
    open_window: bool,
) -> Result<u16, String> {
    let serial = resolve_serial(serial_opt)?;
    if let Some(existing_port) = resolve_active_live_port(&serial)
        && tiny_http_get(existing_port, "/api/control-gate", 60).is_ok()
    {
        return Ok(existing_port);
    }
    if tiny_http_get(ui_port, "/api/control-gate", 60).is_ok() {
        let _ = fs::write(live_port_discovery_file(&serial), ui_port.to_string());
        return Ok(ui_port);
    }

    let exe = env::current_exe().map_err(|e| format!("Failed resolving current exe: {}", e))?;
    let priv_str = match privilege {
        PrivilegeMode::Auto => "auto",
        PrivilegeMode::Root => "root",
        PrivilegeMode::Shell => "shell",
    };

    #[allow(unused_mut)]
    let mut spawned_via_wmi = false;
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe_clean = exe
            .to_string_lossy()
            .to_string()
            .strip_prefix(r"\\?\")
            .unwrap_or(&exe.to_string_lossy())
            .to_string();
        let no_open_arg = if open_window { "" } else { " --no-open" };
        let wmi_cmd_line = format!(
            "\"{}\" -s {} -p {} live --port {}{}",
            exe_clean.replace('\'', "''"),
            serial,
            priv_str,
            ui_port,
            no_open_arg
        );
        // Spawn via WMI Win32_Process with ShowWindow=0 so the GUI overlay breaks away cleanly
        // from sandboxed AI Agent Job Objects (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) with zero console flash!
        let ps_script = format!(
            "$si = New-CimInstance -ClientOnly -ClassName Win32_ProcessStartup -Property @{{ ShowWindow = [uint16]0 }}; \
             $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = '{}'; ProcessStartupInformation = $si }}; \
             if ($r.ReturnValue -eq 0) {{ exit 0 }} else {{ exit 1 }}",
            wmi_cmd_line
        );
        if let Ok(st) = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            spawned_via_wmi = st.success();
        }
    }

    if !spawned_via_wmi {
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
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        }

        cmd.spawn()
            .map_err(|e| format!("Failed spawning background visual deck: {}", e))?;
    }

    let deadline = Instant::now() + Duration::from_millis(3200);
    while Instant::now() < deadline {
        if tiny_http_get(ui_port, "/api/control-gate", 80).is_ok() {
            return Ok(ui_port);
        }
        thread::sleep(Duration::from_millis(55));
    }

    Err(format!(
        "Timed out waiting for background Visual Deck on 127.0.0.1:{}",
        ui_port
    ))
}

/// Gracefully shuts down any detached Visual Deck hub, switching the device back to pure Headless mode.
pub fn stop_background_visual_deck(serial_opt: Option<&str>) -> Result<Option<u16>, String> {
    let serial = resolve_serial(serial_opt)?;
    let marker = live_port_discovery_file(&serial);
    let port_opt = resolve_active_live_port(&serial);
    let _ = fs::remove_file(&marker);
    if let Some(port) = port_opt
        && tiny_http_post(port, "/api/shutdown", "{}", 150).is_ok()
    {
        return Ok(Some(port));
    }
    Ok(None)
}

pub fn query_visual_deck_url(serial: &str) -> Option<String> {
    let port = resolve_active_live_port(serial)?;
    if tiny_http_get(port, "/api/control-gate", 60).is_ok() {
        Some(format!("http://127.0.0.1:{}", port))
    } else {
        None
    }
}

pub fn run_live_server(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    ui_port: u16,
    auto_open_window: bool,
    auto_wake: bool,
) -> Result<(), String> {
    // Self-verify RFC 6455 SHA-1 + Base64 handshake vector
    debug_assert_eq!(
        compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    let mut boot_client = DaemonClient::connect_or_spawn(serial_opt, privilege)?;
    if auto_wake {
        let _ = boot_client.request("wake");
    }
    let info_raw = boot_client.request("info")?;
    let serial = boot_client.serial.clone();
    let video_fwd_port = ensure_video_forward_port(&serial)?;

    let bind_addr = format!("127.0.0.1:{}", ui_port);
    let listener = TcpListener::bind(&bind_addr)
        .map_err(|e| format!("Failed binding Live Deck on {}: {}", bind_addr, e))?;

    let marker_file = live_port_discovery_file(&serial);
    let _ = fs::write(&marker_file, ui_port.to_string());

    let info_v: Value = serde_json::from_str(&info_raw).unwrap_or_else(|_| json!({}));
    let model = info_v.get("model").and_then(|s| s.as_str()).unwrap_or("-");
    let rom = info_v.get("rom").and_then(|s| s.as_str()).unwrap_or("-");

    let url = format!("http://127.0.0.1:{}", ui_port);
    println!("DroidDOM v0.3 Live Overlay");
    println!("  Device  : {} ({} · {})", serial, model, rom);
    println!(
        "  Stream  : 60fps H.264 (127.0.0.1:{} -> device:27919)",
        video_fwd_port
    );
    println!("  Overlay : {}", url);

    let overlay_proxy = Arc::new(Mutex::new(None));
    let hub = Arc::new(LiveHub {
        serial,
        privilege,
        control: Mutex::new(ControlState {
            mode: "agent".into(),
            reason: "Autopilot active · Touch screen to take over".into(),
        }),
        ws_clients: Mutex::new(Vec::new()),
        overlay_proxy: Arc::clone(&overlay_proxy),
    });

    let accept_hub = Arc::clone(&hub);
    let accept_handle = thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(stream) = incoming else { continue };
            stream.set_nodelay(true).ok();
            let hub_clone = Arc::clone(&accept_hub);
            thread::spawn(move || {
                let _ = handle_http_or_ws(stream, hub_clone);
            });
        }
    });

    if auto_open_window {
        if let Err(err) =
            crate::overlay_win::run_transparent_overlay(&url, overlay_proxy, marker_file.clone())
        {
            eprintln!(
                "[DroidDOM] Transparent native overlay unavailable ({}), falling back to standalone app window.",
                err
            );
            launch_standalone_deck_window(&url);
            let _ = accept_handle.join();
        }
    } else {
        let _ = accept_handle.join();
    }

    let _ = fs::remove_file(&marker_file);
    Ok(())
}

fn launch_standalone_deck_window(url: &str) {
    #[cfg(target_os = "windows")]
    {
        // Prefer chromeless standalone app window (native iPhone-Mirroring / scrcpy window feel)
        let app_arg = format!("--app={}", url);
        let win_size = "--window-size=540,940";
        let edge_paths = [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        ];
        for p in edge_paths {
            if std::path::Path::new(p).exists()
                && Command::new(p).args([&app_arg, win_size]).spawn().is_ok()
            {
                return;
            }
        }
        let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

fn handle_http_or_ws(mut stream: TcpStream, hub: Arc<LiveHub>) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_millis(5000)))
        .ok();
    let cloned = stream.try_clone().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(cloned);

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).map_err(|e| e.to_string())? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(());
    }
    let method = parts[0];
    let raw_path = parts[1];
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_len: usize = 0;
    let mut ws_key: Option<String> = None;

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key_lower = k.trim().to_ascii_lowercase();
            let val_trim = v.trim();
            if key_lower == "content-length" {
                content_len = val_trim.parse::<usize>().unwrap_or(0);
            } else if key_lower == "sec-websocket-key" {
                ws_key = Some(val_trim.to_string());
            }
        }
    }

    if method == "GET" && path == "/ws" {
        let Some(key) = ws_key else {
            return write_http_response(
                &mut stream,
                400,
                "text/plain",
                b"Missing Sec-WebSocket-Key",
            );
        };
        return serve_websocket_client(stream, hub, &key);
    }

    let mut body_bytes = vec![0u8; content_len.min(2 * 1024 * 1024)];
    if !body_bytes.is_empty() {
        reader
            .read_exact(&mut body_bytes)
            .map_err(|e| e.to_string())?;
    }
    let body_str = String::from_utf8_lossy(&body_bytes);

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => write_http_response(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            LIVE_DECK_HTML.as_bytes(),
        ),

        ("GET", "/api/control-gate") => {
            let st = hub.control.lock().unwrap().clone();
            let j = json!({ "ok": true, "mode": st.mode, "reason": st.reason }).to_string();
            write_http_response(&mut stream, 200, "application/json", j.as_bytes())
        }

        ("POST", "/api/control") => {
            let v: Value = serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}));
            let mode = v
                .get("mode")
                .and_then(|s| s.as_str())
                .unwrap_or("agent")
                .to_string();
            let reason = v
                .get("reason")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            {
                let mut guard = hub.control.lock().unwrap();
                guard.mode = mode.clone();
                guard.reason = reason.clone();
            }
            persist_control_gate(&hub.serial, &mode, &reason);
            let ws_msg = json!({
                "type": "control_state",
                "mode": mode,
                "reason": reason
            })
            .to_string();
            hub.broadcast_text(&ws_msg);

            let resp = json!({ "ok": true, "mode": mode, "reason": reason }).to_string();
            write_http_response(&mut stream, 200, "application/json", resp.as_bytes())
        }

        ("POST", "/api/telemetry") => {
            if let Ok(mut v) = serde_json::from_str::<Value>(&body_str) {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("type".into(), json!("agent_action"));
                }
                hub.broadcast_text(&v.to_string());
            }
            write_http_response(&mut stream, 200, "application/json", br#"{"ok":true}"#)
        }

        ("GET", "/api/xray") => {
            let t0 = Instant::now();
            let mut client = DaemonClient::connect_or_spawn(Some(&hub.serial), hub.privilege)?;
            let raw = client.request("snapshot\t-1\t0")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let snap: RawSnapshot =
                serde_json::from_str(&raw).map_err(|e| format!("Snapshot JSON error: {}", e))?;
            let compiled = compile_semantic_dom(&hub.serial, &snap, &[], false);

            let cache_path = state_cache_path(&hub.serial);
            let _ = fs::write(
                &cache_path,
                serde_json::to_string(&compiled.state).unwrap_or_default(),
            );

            let elements: Vec<_> = compiled.state.elements.values().cloned().collect();
            hub.broadcast_text(
                &json!({
                    "type": "agent_action",
                    "op": "snapshot",
                    "latency_ms": rtt_ms,
                    "refs_count": elements.len(),
                    "label": format!("X-Ray DOM Scan ({} @refs)", elements.len())
                })
                .to_string(),
            );

            let out = json!({
                "ok": true,
                "latency_ms": rtt_ms,
                "elements": elements
            })
            .to_string();
            write_http_response(&mut stream, 200, "application/json", out.as_bytes())
        }

        ("POST", "/api/act") => {
            let v: Value = serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}));
            let ref_id = v.get("ref_id").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
            let label = v
                .get("label")
                .and_then(|s| s.as_str())
                .unwrap_or("X-Ray click")
                .to_string();

            let cache_path = state_cache_path(&hub.serial);
            let state_raw = fs::read_to_string(&cache_path)
                .map_err(|_| "No snapshot cache; scan DOM first.".to_string())?;
            let state: PersistedSessionState =
                serde_json::from_str(&state_raw).map_err(|e| e.to_string())?;
            let Some(el) = state.elements.get(&ref_id) else {
                return write_http_response(
                    &mut stream,
                    404,
                    "application/json",
                    br#"{"ok":false,"error":"ref not found"}"#,
                );
            };

            let t0 = Instant::now();
            let res_str = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                cdp::click_css_selector(&hub.serial, sock, 0, sel)?.to_string()
            } else {
                let mut client = DaemonClient::connect_or_spawn(Some(&hub.serial), hub.privilege)?;
                client.request(&format!("click_node\t{}", el.raw_id))?
            };
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            hub.broadcast_text(
                &json!({
                    "type": "agent_action",
                    "op": "click",
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": label,
                    "latency_ms": rtt_ms
                })
                .to_string(),
            );

            write_http_response(&mut stream, 200, "application/json", res_str.as_bytes())
        }

        ("POST", "/api/human-input") => {
            let v: Value = serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}));
            let op = v.get("op").and_then(|s| s.as_str()).unwrap_or("");
            let mut client = DaemonClient::connect_or_spawn(Some(&hub.serial), hub.privilege)?;
            let cmd = match op {
                "tap" => {
                    let x = v.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0);
                    let y = v.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0);
                    format!("tap\t{}\t{}", x, y)
                }
                "swipe" => {
                    let x1 = v.get("x1").and_then(|n| n.as_f64()).unwrap_or(0.0);
                    let y1 = v.get("y1").and_then(|n| n.as_f64()).unwrap_or(0.0);
                    let x2 = v.get("x2").and_then(|n| n.as_f64()).unwrap_or(0.0);
                    let y2 = v.get("y2").and_then(|n| n.as_f64()).unwrap_or(0.0);
                    let ms = v.get("ms").and_then(|n| n.as_u64()).unwrap_or(260);
                    format!("swipe\t{}\t{}\t{}\t{}\t{}", x1, y1, x2, y2, ms)
                }
                "key" => {
                    let kc = v.get("keycode").and_then(|n| n.as_i64()).unwrap_or(4);
                    format!("key\t{}", kc)
                }
                "wake" => "wake".to_string(),
                _ => {
                    return write_http_response(
                        &mut stream,
                        400,
                        "application/json",
                        br#"{"ok":false}"#,
                    );
                }
            };
            let resp = client.request(&cmd)?;
            write_http_response(&mut stream, 200, "application/json", resp.as_bytes())
        }

        ("POST", "/api/shutdown") => {
            let _ = fs::remove_file(live_port_discovery_file(&hub.serial));
            let _ = write_http_response(
                &mut stream,
                200,
                "application/json",
                br#"{"ok":true,"stopped":true}"#,
            );
            if let Ok(guard) = hub.overlay_proxy.lock()
                && let Some(proxy) = guard.as_ref()
            {
                let _ = proxy.send_event(crate::overlay_win::OverlayCmd::Close);
            }
            thread::spawn(|| {
                thread::sleep(Duration::from_millis(80));
                std::process::exit(0);
            });
            Ok(())
        }

        _ => write_http_response(&mut stream, 404, "text/plain", b"Not Found"),
    }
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
    let ws_writer = Arc::new(Mutex::new(ws_stream));
    hub.ws_clients.lock().unwrap().push(Arc::clone(&ws_writer));

    // 1. Send initial device hardware metadata + control mode
    if let Ok(mut client) = DaemonClient::connect_or_spawn(Some(&hub.serial), hub.privilege)
        && let Ok(info_str) = client.request("info")
        && let Ok(mut v) = serde_json::from_str::<Value>(&info_str)
    {
        if let Some(obj) = v.as_object_mut() {
            obj.insert("type".into(), json!("device_info"));
        }
        let _ = send_ws_frame(&ws_writer, 0x81, v.to_string().as_bytes());
    }
    {
        let st = hub.control.lock().unwrap().clone();
        let ctrl_msg = json!({
            "type": "control_state",
            "mode": st.mode,
            "reason": st.reason
        })
        .to_string();
        let _ = send_ws_frame(&ws_writer, 0x81, ctrl_msg.as_bytes());
    }

    // 2. Connect to on-device 60fps H.264 ScreenStreamer (port 27919)
    let video_port = ensure_video_forward_port(&hub.serial)?;
    let video_sock = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], video_port)),
        Duration::from_millis(2000),
    )
    .map_err(|e| format!("Video stream connect failed: {}", e))?;
    video_sock.set_nodelay(true).ok();
    let video_killer = video_sock.try_clone().map_err(|e| e.to_string())?;

    // Spawn WS incoming frame reader (handles Ping/Close and shuts down video encoder on tab close)
    let ws_writer_for_pong = Arc::clone(&ws_writer);
    thread::spawn(move || {
        let mut r = ws_reader_sock;
        loop {
            match read_client_ws_opcode(&mut r) {
                Ok(0x8) | Err(_) => {
                    let _ = video_killer.shutdown(Shutdown::Both);
                    break;
                }
                Ok(0x9) => {
                    let _ = send_ws_frame(&ws_writer_for_pong, 0x8A, &[]);
                }
                Ok(_) => {}
            }
        }
    });

    // 3. Stream H.264 header + binary NAL chunks directly to WebCodecs
    let mut vid_reader = BufReader::with_capacity(64 * 1024, video_sock);
    let mut hdr_line = String::new();
    let n = vid_reader
        .read_line(&mut hdr_line)
        .map_err(|e| format!("Video header read error: {}", e))?;
    if n == 0 {
        return Ok(());
    }
    if let Ok(mut hdr_v) = serde_json::from_str::<Value>(hdr_line.trim()) {
        if let Some(obj) = hdr_v.as_object_mut() {
            obj.insert("type".into(), json!("stream_init"));
        }
        send_ws_frame(&ws_writer, 0x81, hdr_v.to_string().as_bytes())?;
    }

    let mut chunk_hdr = [0u8; 5];
    let mut frame_buf: Vec<u8> = Vec::with_capacity(128 * 1024);

    loop {
        if vid_reader.read_exact(&mut chunk_hdr).is_err() {
            break;
        }
        let is_key = chunk_hdr[0];
        let payload_len =
            u32::from_be_bytes([chunk_hdr[1], chunk_hdr[2], chunk_hdr[3], chunk_hdr[4]]) as usize;
        if payload_len == 0 || payload_len > 8 * 1024 * 1024 {
            break;
        }
        frame_buf.resize(1 + payload_len, 0);
        frame_buf[0] = is_key;
        if vid_reader.read_exact(&mut frame_buf[1..]).is_err() {
            break;
        }
        if send_ws_frame(&ws_writer, 0x82, &frame_buf).is_err() {
            break;
        }
    }

    Ok(())
}

fn send_ws_frame(
    writer_arc: &Arc<Mutex<TcpStream>>,
    first_byte: u8,
    payload: &[u8],
) -> Result<(), String> {
    let raw = encode_ws_frame(first_byte, payload);
    let mut sock = writer_arc
        .lock()
        .map_err(|_| "WS mutex poisoned".to_string())?;
    sock.write_all(&raw)
        .and_then(|_| sock.flush())
        .map_err(|e| e.to_string())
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

fn read_client_ws_opcode(stream: &mut TcpStream) -> Result<u8, ()> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).map_err(|_| ())?;
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7F) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).map_err(|_| ())?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).map_err(|_| ())?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let skip = len + if masked { 4 } else { 0 };
    if skip > 0 && skip <= 1024 * 1024 {
        let mut discard = vec![0u8; skip];
        stream.read_exact(&mut discard).map_err(|_| ())?;
    }
    Ok(opcode)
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
        404 => "Not Found",
        _ => "Error",
    };
    let hdr = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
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

fn tiny_http_get(port: u16, path: &str, timeout_ms: u64) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(timeout_ms),
    )
    .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(400)))
        .ok();
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        path, port
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|e| e.to_string())?;
    Ok(resp.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}

fn tiny_http_post(
    port: u16,
    path: &str,
    json_body: &str,
    timeout_ms: u64,
) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(timeout_ms),
    )
    .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(400)))
        .ok();
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        port,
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
    Ok(resp.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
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

    for chunk in padded.chunks_exact(64) {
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
