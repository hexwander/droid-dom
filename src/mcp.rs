use crate::adb::{DaemonClient, PrivilegeMode, resolve_serial, state_cache_path};
use crate::adb_ops;
use crate::cdp;
use crate::compiler::{
    CdpAttachment, PersistedSessionState, RawSnapshot, compile_semantic_dom, compute_diff,
};
use crate::connect;
use crate::fleet;
use crate::live::{self, UiMode};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcFraming {
    Newline,
    ContentLength,
}

fn read_rpc_message<R: BufRead>(reader: &mut R) -> io::Result<Option<(Value, RpcFraming)>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // 1. Standard MCP 2024-11-05 / 2025-03-26 stdio framing: newline-delimited JSON
        if trimmed.starts_with('{') {
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                return Ok(Some((val, RpcFraming::Newline)));
            }
            continue;
        }

        // 2. Legacy LSP-style Content-Length header framing (used by older MCP/LSP hosts)
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            let len: usize = rest
                .trim()
                .parse()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            // Consume remaining headers up to blank line
            loop {
                let mut hdr = String::new();
                let hn = reader.read_line(&mut hdr)?;
                if hn == 0 || hdr.trim().is_empty() {
                    break;
                }
            }

            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf)?;
            let val = serde_json::from_slice::<Value>(&buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(Some((val, RpcFraming::ContentLength)));
        }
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

fn parse_flexible_ref(val: Option<&Value>) -> Result<usize, String> {
    match val {
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| v as usize)
            .ok_or_else(|| "Invalid numeric ref_id".to_string()),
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

pub fn run_mcp_stdio_server(
    default_serial: Option<String>,
    mode: PrivilegeMode,
    mut ui_mode: UiMode,
) -> Result<(), String> {
    if ui_mode == UiMode::Visual {
        let _ = live::ensure_background_visual_deck(
            default_serial.as_deref(),
            mode,
            live::DEFAULT_LIVE_UI_PORT,
            true,
        );
    }

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout = io::stdout();

    while let Some((req, framing)) = read_rpc_message(&mut reader).map_err(|e| e.to_string())? {
        let id = req.get("id").cloned().filter(|v| !v.is_null());
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

        // JSON-RPC notifications (e.g. `notifications/initialized`, `notifications/cancelled`) have no `id`
        let Some(req_id) = id else {
            continue;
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
                        "instructions": "Use `android_snapshot` first to inspect live @ref elements (<15ms), `android_open` to launch apps/URLs/Settings directly, `android_click`/`android_type`/`android_scroll` with concise `label` descriptions, and `android_handoff` on CAPTCHA/2FA/payment screens.",
                        "serverInfo": {
                            "name": "droiddom",
                            "version": "0.3.0"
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
                let tool_name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));

                if tool_name == "android_screenshot" {
                    let target_serial = args
                        .get("serial")
                        .and_then(|v| v.as_str())
                        .or(default_serial.as_deref());
                    let max_w = args
                        .get("max_width")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(720) as i32;
                    let out_p = args
                        .get("output_path")
                        .and_then(|v| v.as_str())
                        .map(std::path::PathBuf::from);
                    match adb_ops::capture_screenshot(
                        target_serial,
                        mode,
                        out_p.as_deref(),
                        max_w,
                        82,
                        false,
                    ) {
                        Ok(shot) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": format!(
                                            "Captured {}x{} screenshot in {:.1}ms (saved to {})",
                                            shot.width,
                                            shot.height,
                                            shot.elapsed_ms,
                                            shot.path.display()
                                        )
                                    },
                                    {
                                        "type": "image",
                                        "data": shot.base64_data,
                                        "mimeType": shot.mime
                                    }
                                ]
                            }
                        }),
                        Err(err_msg) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "isError": true,
                                "content": [{ "type": "text", "text": err_msg }]
                            }
                        }),
                    }
                } else {
                    match handle_tool_call(
                        default_serial.as_deref(),
                        mode,
                        &mut ui_mode,
                        tool_name,
                        &args,
                    ) {
                        Ok(text) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "content": [{ "type": "text", "text": text }]
                            }
                        }),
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
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("Method not found: {}", method) }
            }),
        };

        write_rpc_message(&mut stdout, &response, framing).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "android_list_devices",
            "description": "List all connected Android 10-17+ fleet devices in parallel with ROM, SDK, Root status, Warm RTT, and live WebView sockets.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "android_set_mode",
            "description": "Switch DroidDOM between pure zero-UI `headless` mode (0% video overhead) and `visual` mode (spawns the frameless transparent 60fps desktop phone mirror with 3D LiDAR Point-Cloud & Comet Pointer VFX).",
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
            "name": "android_open",
            "description": "Launch any Android app, URL deep-link, or Settings screen directly in 1 step. Accepts URLs (`https://...`), Settings aliases (`settings`, `wifi`, `bluetooth`, `display`, `about`, `apps`, `developer`), package names (`com.android.chrome`, `com.taobao.idlefish`), or keywords (`calculator`, `camera`, `chrome`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "target": { "type": "string", "description": "URL, settings alias, package name, or app keyword" },
                    "label": { "type": "string", "description": "Optional intent badge shown in Visual Mode" }
                },
                "required": ["target"]
            }
        },
        {
            "name": "android_snapshot",
            "description": "Capture a <15ms Z-order-culled semantic @ref DOM (Native + Compose + Flutter Semantics + WebView AXTree + optional live CDP splicing).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Optional target device serial for multi-phone fleets" },
                    "display_id": { "type": "integer", "description": "Optional foldable/external display ID" },
                    "wake_if_needed": { "type": "boolean", "description": "Auto-wake screen & dismiss swipe keyguard before capture (default: true)" },
                    "cdp": { "type": "boolean", "description": "Also splice live WebView/Browser DOM over Chrome DevTools Protocol sockets" },
                    "diff": { "type": "boolean", "description": "Return only semantic delta against previous snapshot" }
                }
            }
        },
        {
            "name": "android_click",
            "description": "Click any @ref element (Native, Compose/Flutter virtual node, or CDP WebView CSS selector). Pass `ref_id` from the latest `android_snapshot`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "ref_id": { "type": ["integer", "string"], "description": "Numeric @ref ID (e.g. 10)" },
                    "long_press": { "type": "boolean" },
                    "label": { "type": "string", "description": "Concise 3-6 word intent badge shown next to the AI pointer in Visual Mode" }
                },
                "required": ["ref_id"]
            }
        },
        {
            "name": "android_type",
            "description": "Inject full UTF-8 text (including Chinese/Emoji) into any @ref input (Native EditText, Compose, Flutter TextInputPlugin, or React/Vue WebView <input>).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "ref_id": { "type": ["integer", "string"] },
                    "text": { "type": "string" },
                    "label": { "type": "string", "description": "Concise intent badge shown in Visual Mode" }
                },
                "required": ["ref_id", "text"]
            }
        },
        {
            "name": "android_scroll",
            "description": "Scroll a scrollable @ref container forward or backward.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "ref_id": { "type": ["integer", "string"] },
                    "direction": { "type": "string", "enum": ["forward", "backward"] },
                    "label": { "type": "string" }
                },
                "required": ["ref_id"]
            }
        },
        {
            "name": "android_tap",
            "description": "Tap raw screen coordinates (x, y) directly (for canvases, games, or custom surfaces).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "label": { "type": "string" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "android_swipe",
            "description": "Perform a smooth swipe gesture from (x1, y1) to (x2, y2).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "x1": { "type": "number" },
                    "y1": { "type": "number" },
                    "x2": { "type": "number" },
                    "y2": { "type": "number" },
                    "duration_ms": { "type": "integer", "default": 260 },
                    "label": { "type": "string" }
                },
                "required": ["x1", "y1", "x2", "y2"]
            }
        },
        {
            "name": "android_key",
            "description": "Send Android KeyEvent keycode (4=BACK, 3=HOME, 66=ENTER, 187=RECENTS).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "keycode": { "type": "integer" },
                    "label": { "type": "string" }
                },
                "required": ["keycode"]
            }
        },
        {
            "name": "android_handoff",
            "description": "Hand off control to the human user on CAPTCHA, SMS/2FA, biometric login, or payment screens. Morphs the Neural Live Mirror to Solar-Amber Handoff mode until the user clicks Resume.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "reason": { "type": "string", "description": "Message shown to the human in the Neural Capsule" }
                },
                "required": ["reason"]
            }
        },
        {
            "name": "android_webview_eval",
            "description": "Evaluate JavaScript directly inside an active Android WebView / Chrome / XWeb DevTools socket.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "socket": { "type": "string", "description": "Abstract socket name e.g. chrome_devtools_remote or webview_devtools_remote_1234" },
                    "page_index": { "type": "integer", "default": 0 },
                    "expression": { "type": "string", "description": "JavaScript expression to evaluate" }
                },
                "required": ["socket", "expression"]
            }
        },
        {
            "name": "android_screenshot",
            "description": "Capture an instant ~40ms in-memory screenshot (returned directly as a multimodal MCP image + saved path). Use as visual fallback for Canvas games, CAPTCHAs, QR codes, maps, or proprietary non-DOM views.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "max_width": { "type": "integer", "default": 720, "description": "Max image width in px (0 = full physical resolution)" },
                    "output_path": { "type": "string", "description": "Optional local file path to save the screenshot" }
                }
            }
        },
        {
            "name": "android_clipboard",
            "description": "Read or write the Android phone's system clipboard in <5ms (supports UTF-8 Chinese, URLs, share codes, 2FA codes).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["get", "set"] },
                    "text": { "type": "string", "description": "Text to write when action='set'" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_app",
            "description": "Manage installed Android applications: `list` packages (with optional keyword filter), `current` foreground Activity, `info` version/path, `stop` (am force-stop), `clear` (pm clear), `install` APK, `uninstall`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["list", "current", "info", "stop", "clear", "install", "uninstall"] },
                    "target": { "type": "string", "description": "Package name, filter keyword (for list), or local APK path (for install)" },
                    "scope": { "type": "string", "enum": ["third-party", "all", "system"], "default": "third-party" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_file",
            "description": "Transfer & manage files on Android (`push` auto-refreshes Gallery MediaScanner for images/videos, `pull`, `ls`, `rm`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["push", "pull", "ls", "rm"] },
                    "local_path": { "type": "string" },
                    "remote_path": { "type": "string", "description": "Remote path on phone (defaults to /sdcard/Pictures/ on push)" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_wifi_adb",
            "description": "Manage Wireless ADB (`enable` 1-click USB-to-WiFi switch, `pair`, `connect`, `disconnect`, `ip`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["enable", "pair", "connect", "disconnect", "ip"] },
                    "host_port": { "type": "string", "description": "ip:port for pair/connect/disconnect" },
                    "code": { "type": "string", "description": "6-digit pairing code for Android 11+ pair" },
                    "port": { "type": "integer", "default": 5555 }
                },
                "required": ["action"]
            }
        },
        {
            "name": "android_system",
            "description": "System controls & diagnostics: `notifications` (expand notification shade), `quick-settings`, `collapse`, `logcat` (recent logs or `--crash`), `prop` (`getprop`), `shell` (bounded non-interactive adb shell).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["notifications", "quick-settings", "collapse", "logcat", "prop", "shell"] },
                    "target": { "type": "string", "description": "Property key (for prop), package filter (for logcat), or shell command (for shell)" },
                    "lines": { "type": "integer", "default": 80 },
                    "crash_only": { "type": "boolean", "default": false }
                },
                "required": ["action"]
            }
        }
    ])
}

fn check_mcp_gate(
    serial: &str,
    mode: PrivilegeMode,
    ui_mode: UiMode,
    gate: bool,
) -> Result<(), String> {
    match ui_mode {
        UiMode::Headless => {
            if gate {
                live::enforce_live_control_gate(serial)?;
            }
            Ok(())
        }
        UiMode::Visual => {
            let _ = live::ensure_background_visual_deck(
                Some(serial),
                mode,
                live::DEFAULT_LIVE_UI_PORT,
                true,
            )?;
            if gate {
                live::enforce_live_control_gate(serial)?;
            }
            Ok(())
        }
        UiMode::Auto => {
            if gate {
                live::enforce_live_control_gate(serial)?;
            }
            Ok(())
        }
    }
}

fn send_mcp_telemetry(serial: &str, ui_mode: UiMode, event: Value) {
    if ui_mode != UiMode::Headless {
        live::emit_live_telemetry(serial, event);
    }
}

fn handle_tool_call(
    default_serial: Option<&str>,
    mode: PrivilegeMode,
    ui_mode: &mut UiMode,
    tool_name: &str,
    args: &Value,
) -> Result<String, String> {
    if tool_name == "android_list_devices" {
        let rows = fleet::inspect_fleet_parallel(mode, false)?;
        return serde_json::to_string_pretty(&rows).map_err(|e| e.to_string());
    }

    let target_serial = args
        .get("serial")
        .and_then(|v| v.as_str())
        .or(default_serial);

    if tool_name == "android_set_mode" {
        let req_mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("headless");
        if req_mode == "visual" {
            *ui_mode = UiMode::Visual;
            let p = live::ensure_background_visual_deck(
                target_serial,
                mode,
                live::DEFAULT_LIVE_UI_PORT,
                true,
            )?;
            return Ok(format!("Visual mode enabled -> http://127.0.0.1:{}", p));
        } else {
            *ui_mode = UiMode::Headless;
            let _ = live::stop_background_visual_deck(target_serial)?;
            return Ok("Headless mode enabled (0% video overhead; <15ms DOM bridge active)".into());
        }
    }

    if tool_name == "android_open" {
        let serial = resolve_serial(target_serial)?;
        check_mcp_gate(&serial, mode, *ui_mode, true)?;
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
            *ui_mode,
            json!({
                "op": "open",
                "label": badge,
                "latency_ms": rtt_ms
            }),
        );
        return Ok(out);
    }

    if tool_name == "android_handoff" {
        let reason = args
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("Human verification needed");
        if *ui_mode == UiMode::Visual {
            let _ = live::ensure_background_visual_deck(
                target_serial,
                mode,
                live::DEFAULT_LIVE_UI_PORT,
                true,
            );
        }
        return live::set_live_control_state(target_serial, None, "handoff", reason);
    }

    if tool_name == "android_clipboard" {
        let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");
        return if act == "set" {
            let txt = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            adb_ops::clipboard_set(target_serial, mode, txt)
        } else {
            adb_ops::clipboard_get(target_serial, mode)
        };
    }

    if tool_name == "android_app" {
        let act = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");
        let tgt = args.get("target").and_then(|v| v.as_str()).unwrap_or("");
        let scope = args
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or("third-party");
        return match act {
            "list" => adb_ops::app_list(
                target_serial,
                scope,
                if tgt.is_empty() { None } else { Some(tgt) },
            ),
            "current" => adb_ops::app_current(target_serial),
            "info" => adb_ops::app_info(target_serial, tgt),
            "stop" => adb_ops::app_stop(target_serial, tgt),
            "clear" => adb_ops::app_clear(target_serial, tgt),
            "install" => adb_ops::app_install(target_serial, tgt),
            "uninstall" => adb_ops::app_uninstall(target_serial, tgt, false),
            _ => Err(format!("Unknown android_app action: {}", act)),
        };
    }

    if tool_name == "android_file" {
        let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("ls");
        let loc = args.get("local_path").and_then(|v| v.as_str());
        let rem = args.get("remote_path").and_then(|v| v.as_str());
        return match act {
            "push" => adb_ops::file_push(target_serial, loc.ok_or("Missing local_path")?, rem),
            "pull" => adb_ops::file_pull(target_serial, rem.ok_or("Missing remote_path")?, loc),
            "ls" => adb_ops::file_ls(target_serial, rem.unwrap_or("/sdcard/Download")),
            "rm" => adb_ops::file_rm(target_serial, rem.ok_or("Missing remote_path")?),
            _ => Err(format!("Unknown android_file action: {}", act)),
        };
    }

    if tool_name == "android_wifi_adb" {
        let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("ip");
        let hp = args.get("host_port").and_then(|v| v.as_str());
        let code = args.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let port = args.get("port").and_then(|v| v.as_u64()).unwrap_or(5555) as u16;
        return match act {
            "enable" => adb_ops::wifi_enable_and_connect(target_serial, port),
            "pair" => adb_ops::wifi_pair(hp.ok_or("Missing host_port")?, code),
            "connect" => adb_ops::wifi_connect(hp.ok_or("Missing host_port")?),
            "disconnect" => adb_ops::wifi_disconnect(hp),
            "ip" => {
                let s = resolve_serial(target_serial)?;
                adb_ops::get_device_wifi_ip(&s)
            }
            _ => Err(format!("Unknown android_wifi_adb action: {}", act)),
        };
    }

    if tool_name == "android_system" {
        let act = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("prop");
        let tgt = args.get("target").and_then(|v| v.as_str());
        let lines = args.get("lines").and_then(|v| v.as_u64()).unwrap_or(80) as usize;
        let crash = args
            .get("crash_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        return match act {
            "notifications" | "quick-settings" | "collapse" => {
                adb_ops::sys_statusbar(target_serial, act)
            }
            "logcat" => adb_ops::sys_logcat(target_serial, lines, crash, tgt),
            "prop" => adb_ops::sys_prop(target_serial, tgt),
            "shell" => {
                let s = resolve_serial(target_serial)?;
                check_mcp_gate(&s, mode, *ui_mode, true)?;
                adb_ops::sys_shell(Some(&s), tgt.ok_or("Missing shell command in `target`")?)
            }
            _ => Err(format!("Unknown android_system action: {}", act)),
        };
    }

    if tool_name == "android_webview_eval" {
        let mut client = DaemonClient::connect_or_spawn(target_serial, mode)?;
        check_mcp_gate(&client.serial, mode, *ui_mode, true)?;
        let _ = client.ping();
        let socket = args
            .get("socket")
            .and_then(|v| v.as_str())
            .ok_or("Missing socket")?;
        let page_idx = args.get("page_index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let expr = args
            .get("expression")
            .and_then(|v| v.as_str())
            .ok_or("Missing expression")?;
        let val = cdp::evaluate_in_webview(&client.serial, socket, page_idx, expr)?;
        return serde_json::to_string_pretty(&val).map_err(|e| e.to_string());
    }

    let mut client = DaemonClient::connect_or_spawn(target_serial, mode)?;
    let cache_file = state_cache_path(&client.serial);

    match tool_name {
        "android_snapshot" => {
            check_mcp_gate(&client.serial, mode, *ui_mode, false)?;
            let t0 = Instant::now();
            let disp_arg = args
                .get("display_id")
                .and_then(|v| v.as_i64())
                .map(|d| d.to_string())
                .unwrap_or_else(|| "-1".into());
            let wake_flag = if args
                .get("wake_if_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
            {
                "1"
            } else {
                "0"
            };
            let cmd = format!("snapshot\t{}\t{}", disp_arg, wake_flag);
            let raw_json = client.request(&cmd)?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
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
                *ui_mode,
                json!({
                    "op": "snapshot",
                    "latency_ms": rtt_ms,
                    "refs_count": compiled.state.elements.len(),
                    "label": format!("MCP Snapshot ({} @refs)", compiled.state.elements.len())
                }),
            );

            let diff_requested = args.get("diff").and_then(|v| v.as_bool()).unwrap_or(false);
            let out_text = if diff_requested && cache_file.exists() {
                if let Ok(prev_str) = fs::read_to_string(&cache_file) {
                    if let Ok(prev_state) = serde_json::from_str::<PersistedSessionState>(&prev_str)
                    {
                        compute_diff(&prev_state.compact_lines, &compiled.state.compact_lines)
                    } else {
                        compiled.compact_text.clone()
                    }
                } else {
                    compiled.compact_text.clone()
                }
            } else {
                compiled.compact_text.clone()
            };

            let _ = fs::write(
                &cache_file,
                serde_json::to_string(&compiled.state).unwrap_or_default(),
            );
            Ok(out_text)
        }
        "android_click" => {
            check_mcp_gate(&client.serial, mode, *ui_mode, true)?;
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
                cdp::click_css_selector(&client.serial, sock, 0, sel)?.to_string()
            } else {
                let op = if long_press {
                    "long_click_node"
                } else {
                    "click_node"
                };
                client.request(&format!("{}\t{}", op, el.raw_id))?
            };
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            send_mcp_telemetry(
                &client.serial,
                *ui_mode,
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
            check_mcp_gate(&client.serial, mode, *ui_mode, true)?;
            let ref_id = parse_flexible_ref(args.get("ref_id"))?;
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .replace(['\t', '\n', '\r'], " ");
            let state = load_state(&cache_file)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@ref {} not found", ref_id))?;

            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Type -> @{}", ref_id));

            let t0 = Instant::now();
            let res = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                cdp::fill_css_selector(&client.serial, sock, 0, sel, &text)?.to_string()
            } else {
                client.request(&format!("set_text\t{}\t{}", el.raw_id, text))?
            };
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            send_mcp_telemetry(
                &client.serial,
                *ui_mode,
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
            check_mcp_gate(&client.serial, mode, *ui_mode, true)?;
            let ref_id = parse_flexible_ref(args.get("ref_id"))?;
            let dir = args
                .get("direction")
                .and_then(|v| v.as_str())
                .unwrap_or("forward");
            let state = load_state(&cache_file)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@ref {} not found", ref_id))?;

            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Scroll {} @{}", dir, ref_id));

            let t0 = Instant::now();
            let res = client.request(&format!("scroll_node\t{}\t{}", el.raw_id, dir))?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            send_mcp_telemetry(
                &client.serial,
                *ui_mode,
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
            check_mcp_gate(&client.serial, mode, *ui_mode, true)?;
            let x = args.get("x").and_then(|v| v.as_f64()).ok_or("Missing x")? as f32;
            let y = args.get("y").and_then(|v| v.as_f64()).ok_or("Missing y")? as f32;
            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Tap ({:.0}, {:.0})", x, y));
            let t0 = Instant::now();
            let res = client.request(&format!("tap\t{}\t{}", x, y))?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            send_mcp_telemetry(
                &client.serial,
                *ui_mode,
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
            check_mcp_gate(&client.serial, mode, *ui_mode, true)?;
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
            let dur = args
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(260);
            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    format!("MCP Swipe ({:.0},{:.0})->({:.0},{:.0})", x1, y1, x2, y2)
                });
            let t0 = Instant::now();
            let res = client.request(&format!("swipe\t{}\t{}\t{}\t{}\t{}", x1, y1, x2, y2, dur))?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            send_mcp_telemetry(
                &client.serial,
                *ui_mode,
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
            check_mcp_gate(&client.serial, mode, *ui_mode, true)?;
            let keycode = args
                .get("keycode")
                .and_then(|v| v.as_i64())
                .ok_or("Missing keycode")?;
            let badge = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("MCP Key {}", keycode));
            let t0 = Instant::now();
            let res = client.request(&format!("key\t{}", keycode))?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            send_mcp_telemetry(
                &client.serial,
                *ui_mode,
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

fn load_state(path: &std::path::Path) -> Result<PersistedSessionState, String> {
    let data = fs::read_to_string(path)
        .map_err(|_| "No cached snapshot found. Call android_snapshot first.".to_string())?;
    serde_json::from_str(&data).map_err(|e| e.to_string())
}
