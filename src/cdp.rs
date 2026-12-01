use crate::adb::validate_serial;
use crate::adb_ops::run_adb_timeout;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

const MAX_WS_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebViewSocketEndpoint {
    pub socket: String,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub pkg: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpPageTarget {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, rename = "type")]
    pub target_type: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    pub ws_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpDomItem {
    pub tag: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub href: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub placeholder: String,
    pub selector: String,
    pub rect: [i32; 4], // [left, top, right, bottom] in device CSS*DPR pixels
}

fn validate_socket_name(socket_name: &str) -> Result<(), String> {
    if socket_name.is_empty() || socket_name.len() > 128 || socket_name.starts_with('-') {
        return Err(format!(
            "Invalid abstract CDP socket name '{}'",
            socket_name
        ));
    }
    if !socket_name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'@' | b'/'))
    {
        return Err(format!(
            "Invalid abstract CDP socket name '{}': disallowed characters",
            socket_name
        ));
    }
    Ok(())
}

/// Validates a CDP WebSocket request path (`^/devtools/(page|browser)/[A-Za-z0-9._-]+$`).
pub fn validate_ws_path(path: &str) -> Result<(), String> {
    let rest = path
        .strip_prefix("/devtools/page/")
        .or_else(|| path.strip_prefix("/devtools/browser/"))
        .ok_or_else(|| {
            format!(
                "Invalid CDP WebSocket path '{}': must match ^/devtools/(page|browser)/[A-Za-z0-9._-]+$",
                path
            )
        })?;
    if rest.is_empty()
        || rest.len() > 256
        || rest.contains("..")
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "Invalid CDP WebSocket path '{}': invalid target identifier",
            path
        ));
    }
    Ok(())
}

struct ScopedForward {
    serial: String,
    port: u16,
}

impl ScopedForward {
    fn bind(serial: &str, abstract_socket: &str) -> Result<Self, String> {
        validate_serial(serial)?;
        validate_socket_name(abstract_socket)?;
        let remote = format!("localabstract:{}", abstract_socket);
        let port_str = run_adb_timeout(&["-s", serial, "forward", "tcp:0", &remote], 5000)
            .map_err(|e| format!("adb forward {} failed: {}", remote, e))?;
        let port = port_str
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("Invalid port '{}' from adb forward: {}", port_str, e))?;
        Ok(Self {
            serial: serial.to_string(),
            port,
        })
    }
}

impl Drop for ScopedForward {
    fn drop(&mut self) {
        let local = format!("tcp:{}", self.port);
        let _ = run_adb_timeout(&["-s", &self.serial, "forward", "--remove", &local], 3000);
    }
}

pub fn list_targets_for_socket(
    serial: &str,
    socket_name: &str,
) -> Result<Vec<CdpPageTarget>, String> {
    let fwd = ScopedForward::bind(serial, socket_name)?;
    http_get_json_targets(fwd.port)
}

fn http_get_json_targets(port: u16) -> Result<Vec<CdpPageTarget>, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
        .map_err(|e| format!("Connect CDP HTTP failed: {}", e))?;
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_millis(1500)))
        .ok();
    stream.set_nodelay(true).ok();

    let req = "GET /json/list HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("CDP HTTP write failed: {}", e))?;
    stream
        .flush()
        .map_err(|e| format!("CDP HTTP flush failed: {}", e))?;

    let raw = read_http_response(&mut stream)?;

    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.trim())
        .ok_or_else(|| "Invalid HTTP response from WebView DevTools socket".to_string())?;

    // Handle chunked transfer encoding if present, otherwise parse JSON array directly
    let json_slice = if let Some(start) = body.find('[') {
        if let Some(end) = body.rfind(']') {
            &body[start..=end]
        } else {
            body
        }
    } else {
        body
    };

    let targets: Vec<CdpPageTarget> = serde_json::from_str(json_slice)
        .map_err(|e| format!("CDP /json/list parse error: {}", e))?;
    Ok(targets
        .into_iter()
        .filter(|t| t.target_type == "page" || t.target_type == "webview" || !t.ws_url.is_empty())
        .collect())
}

fn resolve_target<'a>(
    targets: &'a [CdpPageTarget],
    socket_name: &str,
    target_id: Option<&str>,
    page_index: usize,
) -> Result<&'a CdpPageTarget, String> {
    if let Some(tid) = target_id.map(str::trim).filter(|s| !s.is_empty()) {
        targets.iter().find(|t| t.id == tid).ok_or_else(|| {
            format!(
                "WebView target '{}' not found on socket {} (capture a fresh CDP snapshot)",
                tid, socket_name
            )
        })
    } else {
        targets.get(page_index).ok_or_else(|| {
            format!(
                "No WebView page at index {} on socket {}",
                page_index, socket_name
            )
        })
    }
}

fn evaluate_in_target(
    serial: &str,
    socket_name: &str,
    target_id: Option<&str>,
    page_index: usize,
    js_expression: &str,
) -> Result<Value, String> {
    let fwd = ScopedForward::bind(serial, socket_name)?;
    let targets = http_get_json_targets(fwd.port)?;
    let target = resolve_target(&targets, socket_name, target_id, page_index)?;

    let ws_path = extract_ws_path(&target.ws_url, &target.id)?;
    let mut ws = MiniWebSocket::connect(fwd.port, &ws_path)?;

    let cmd = json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {
            "expression": js_expression,
            "returnByValue": true,
            "awaitPromise": true
        }
    });
    ws.send_text(&cmd.to_string())?;

    for _ in 0..20 {
        let msg = ws.read_text()?;
        let val: Value = serde_json::from_str(&msg).map_err(|e| e.to_string())?;
        if val.get("id").and_then(|v| v.as_i64()) == Some(1) {
            if let Some(err) = val.get("error") {
                return Err(format!("CDP error: {}", err));
            }
            if let Some(exc) = val.pointer("/result/exceptionDetails") {
                return Err(format!("JS exception: {}", exc));
            }
            return Ok(val
                .pointer("/result/result/value")
                .cloned()
                .unwrap_or(Value::Null));
        }
    }
    Err("Timed out waiting for CDP Runtime.evaluate response".into())
}

pub fn evaluate_in_webview(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    js_expression: &str,
) -> Result<Value, String> {
    evaluate_in_target(serial, socket_name, None, page_index, js_expression)
}

pub fn extract_interactive_dom(
    serial: &str,
    socket_name: &str,
    page_index: usize,
) -> Result<(CdpPageTarget, Vec<CdpDomItem>), String> {
    let fwd = ScopedForward::bind(serial, socket_name)?;
    let targets = http_get_json_targets(fwd.port)?;
    let target = resolve_target(&targets, socket_name, None, page_index)?.clone();

    let ws_path = extract_ws_path(&target.ws_url, &target.id)?;
    let mut ws = MiniWebSocket::connect(fwd.port, &ws_path)?;

    let dom_walker_js = r#"(() => {
      const dpr = window.devicePixelRatio || 1;
      const vv = window.visualViewport;
      const vvScale = vv ? (vv.scale || 1) : 1;
      const vvOffX = vv ? (vv.offsetLeft || 0) : 0;
      const vvOffY = vv ? (vv.offsetTop || 0) : 0;
      const vw = vv ? vv.width : window.innerWidth;
      const vh = vv ? vv.height : window.innerHeight;
      const sel = 'a[href],button,input,textarea,select,[role="button"],[role="link"],[role="tab"],[role="menuitem"],[onclick],h1,h2,h3';
      const nodes = Array.from(document.querySelectorAll(sel));
      const out = [];
      const cssPath = (el) => {
        if (el.id) return '#' + CSS.escape(el.id);
        const tag = el.tagName.toLowerCase();
        if (el.name) return `${tag}[name="${CSS.escape(el.name)}"]`;
        const parent = el.parentElement;
        if (!parent) return tag;
        const idx = Array.from(parent.children).filter(c => c.tagName === el.tagName).indexOf(el) + 1;
        return `${cssPath(parent)} > ${tag}:nth-of-type(${idx})`;
      };
      for (const el of nodes) {
        if (out.length >= 80) break;
        const r = el.getBoundingClientRect();
        const vx1 = (r.left - vvOffX) * vvScale;
        const vy1 = (r.top - vvOffY) * vvScale;
        const vx2 = (r.right - vvOffX) * vvScale;
        const vy2 = (r.bottom - vvOffY) * vvScale;
        if (r.width < 4 || r.height < 4 || vy2 <= 0 || vx2 <= 0 || vy1 >= vh * vvScale || vx1 >= vw * vvScale) continue;
        const style = window.getComputedStyle(el);
        if (style.visibility === 'hidden' || style.display === 'none' || parseFloat(style.opacity) === 0) continue;
        const text = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim().slice(0, 90);
        out.push({
          tag: el.tagName.toLowerCase(),
          role: el.getAttribute('role') || '',
          text,
          href: el.href || '',
          value: typeof el.value === 'string' ? el.value.slice(0, 60) : '',
          placeholder: el.getAttribute('placeholder') || '',
          selector: cssPath(el),
          rect: [
            Math.round(vx1 * dpr),
            Math.round(vy1 * dpr),
            Math.round(vx2 * dpr),
            Math.round(vy2 * dpr)
          ]
        });
      }
      return out;
    })()"#;

    let cmd = json!({
        "id": 7,
        "method": "Runtime.evaluate",
        "params": {
            "expression": dom_walker_js,
            "returnByValue": true
        }
    });
    ws.send_text(&cmd.to_string())?;

    for _ in 0..20 {
        let msg = ws.read_text()?;
        let val: Value = serde_json::from_str(&msg).map_err(|e| e.to_string())?;
        if val.get("id").and_then(|v| v.as_i64()) == Some(7) {
            let arr_val = val
                .pointer("/result/result/value")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let items: Vec<CdpDomItem> =
                serde_json::from_value(arr_val).map_err(|e| format!("DOM parse error: {}", e))?;
            return Ok((target, items));
        }
    }
    Err("Timed out reading WebView DOM over CDP".into())
}

fn build_click_selector_js(selector: &str) -> Result<String, String> {
    let escaped = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"(() => {{
            const el = document.querySelector({});
            if (!el) return {{ ok: false, error: "Selector not found" }};
            el.scrollIntoView({{ block: "center", inline: "center" }});
            el.click();
            return {{ ok: true, tag: el.tagName.toLowerCase(), text: (el.innerText || '').trim().slice(0, 40) }};
        }})()"#,
        escaped
    ))
}

fn build_fill_selector_js(selector: &str, value: &str) -> Result<String, String> {
    let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    let val_json = serde_json::to_string(value).map_err(|e| e.to_string())?;
    // React / Vue / Angular compatible native value setter + InputEvent dispatch
    Ok(format!(
        r#"(() => {{
            const el = document.querySelector({});
            if (!el) return {{ ok: false, error: "Selector not found" }};
            el.focus();
            const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
            const desc = Object.getOwnPropertyDescriptor(proto, 'value');
            if (desc && desc.set) {{
                desc.set.call(el, {});
            }} else {{
                el.value = {};
            }}
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return {{ ok: true, value: el.value }};
        }})()"#,
        sel_json, val_json, val_json
    ))
}

pub fn click_css_selector_in_target(
    serial: &str,
    socket_name: &str,
    target_id: Option<&str>,
    selector: &str,
) -> Result<String, String> {
    let js = build_click_selector_js(selector)?;
    let val = evaluate_in_target(serial, socket_name, target_id, 0, &js)?;
    Ok(val.to_string())
}

pub fn fill_css_selector_in_target(
    serial: &str,
    socket_name: &str,
    target_id: Option<&str>,
    selector: &str,
    value: &str,
) -> Result<String, String> {
    let js = build_fill_selector_js(selector, value)?;
    let val = evaluate_in_target(serial, socket_name, target_id, 0, &js)?;
    Ok(val.to_string())
}

#[allow(dead_code)]
pub fn click_css_selector(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    selector: &str,
) -> Result<Value, String> {
    if page_index == 0 {
        let json_str = click_css_selector_in_target(serial, socket_name, None, selector)?;
        serde_json::from_str(&json_str).map_err(|e| e.to_string())
    } else {
        let js = build_click_selector_js(selector)?;
        evaluate_in_target(serial, socket_name, None, page_index, &js)
    }
}

#[allow(dead_code)]
pub fn fill_css_selector(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    selector: &str,
    value: &str,
) -> Result<Value, String> {
    if page_index == 0 {
        let json_str = fill_css_selector_in_target(serial, socket_name, None, selector, value)?;
        serde_json::from_str(&json_str).map_err(|e| e.to_string())
    } else {
        let js = build_fill_selector_js(selector, value)?;
        evaluate_in_target(serial, socket_name, None, page_index, &js)
    }
}

fn extract_ws_path(ws_url: &str, fallback_id: &str) -> Result<String, String> {
    let candidate = if let Some(after_scheme) = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))
        && let Some(slash_idx) = after_scheme.find('/')
    {
        after_scheme[slash_idx..].to_string()
    } else {
        format!("/devtools/page/{}", fallback_id)
    };
    validate_ws_path(&candidate)?;
    Ok(candidate)
}

/// Reads an HTTP response using Content-Length when present so keep-alive Chromium DevTools
/// servers never block waiting for socket EOF, bounded at 8 MiB to prevent OOM.
fn read_http_response(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let mut header_end: Option<usize> = None;
    let mut content_len: Option<usize> = None;

    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > MAX_HTTP_BODY_BYTES {
                    return Err(format!(
                        "Oversized CDP HTTP response (> {} bytes)",
                        MAX_HTTP_BODY_BYTES
                    ));
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let hdr_str = String::from_utf8_lossy(&buf[..end]);
                    for line in hdr_str.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                            && let Ok(parsed) = v.trim().parse::<usize>()
                        {
                            if parsed > MAX_HTTP_BODY_BYTES {
                                return Err(format!(
                                    "CDP HTTP Content-Length {} exceeds 8 MiB cap",
                                    parsed
                                ));
                            }
                            content_len = Some(parsed);
                        }
                    }
                }
                if let (Some(h_end), Some(c_len)) = (header_end, content_len)
                    && buf.len() >= h_end + c_len
                {
                    break;
                }
            }
            Err(e) => {
                if !buf.is_empty() && header_end.is_some() && content_len.is_none() {
                    break;
                }
                return Err(format!("CDP socket read error: {}", e));
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Minimal RFC 6455 WebSocket client over local TcpStream for zero-dependency CDP transport.
struct MiniWebSocket {
    stream: TcpStream,
}

impl MiniWebSocket {
    fn connect(port: u16, path: &str) -> Result<Self, String> {
        validate_ws_path(path)?;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
            .map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_millis(3000)))
            .ok();
        stream
            .set_write_timeout(Some(Duration::from_millis(2000)))
            .ok();
        stream.set_nodelay(true).ok();

        let handshake = format!(
            "GET {} HTTP/1.1\r\n\
             Host: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            path, port
        );
        stream
            .write_all(handshake.as_bytes())
            .map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;

        // Read HTTP 101 response header byte-by-byte until \r\n\r\n so we don't consume WS frames
        let mut hdr = Vec::with_capacity(256);
        let mut b = [0u8; 1];
        while !hdr.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut b).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("EOF during CDP WebSocket handshake".into());
            }
            hdr.push(b[0]);
            if hdr.len() > 8192 {
                return Err("Oversized CDP WebSocket handshake header".into());
            }
        }
        let status = String::from_utf8_lossy(&hdr);
        if !status.starts_with("HTTP/1.1 101") {
            return Err(format!(
                "CDP WebSocket rejected handshake: {}",
                status.lines().next().unwrap_or("")
            ));
        }

        Ok(Self { stream })
    }

    fn send_masked_frame(&mut self, first_byte: u8, payload: &[u8]) -> Result<(), String> {
        let len = payload.len();
        let mask: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

        let mut frame = Vec::with_capacity(len + 14);
        frame.push(first_byte);

        if len <= 125 {
            frame.push(0x80 | (len as u8));
        } else if len <= 65535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }

        frame.extend_from_slice(&mask);
        for (i, &byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[i & 3]);
        }

        self.stream
            .write_all(&frame)
            .map_err(|e| format!("WS write failed: {}", e))?;
        self.stream.flush().map_err(|e| e.to_string())
    }

    fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_masked_frame(0x81, text.as_bytes())
    }

    fn close_with_code(&mut self, code: u16) {
        let _ = self.send_masked_frame(0x88, &code.to_be_bytes());
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn read_text(&mut self) -> Result<String, String> {
        let mut assembled = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            self.stream
                .read_exact(&mut hdr)
                .map_err(|e| format!("WS header read failed: {}", e))?;

            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len_u64 = (hdr[1] & 0x7f) as u64;

            if len_u64 == 126 {
                let mut ext = [0u8; 2];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| e.to_string())?;
                len_u64 = u16::from_be_bytes(ext) as u64;
            } else if len_u64 == 127 {
                let mut ext = [0u8; 8];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| e.to_string())?;
                len_u64 = u64::from_be_bytes(ext);
            }

            // Cap incoming frame size at 8 MiB BEFORE allocating (`TECH-P2-02`)
            if len_u64 > MAX_WS_FRAME_BYTES as u64 {
                self.close_with_code(1009);
                return Err(format!(
                    "CDP WebSocket frame size {} exceeds 8 MiB limit; closed connection",
                    len_u64
                ));
            }
            let len = len_u64 as usize;

            if assembled.len().saturating_add(len) > MAX_WS_FRAME_BYTES {
                self.close_with_code(1009);
                return Err(format!(
                    "CDP WebSocket assembled message exceeds 8 MiB limit ({} bytes); closed connection",
                    assembled.len().saturating_add(len)
                ));
            }

            let mut mask = [0u8; 4];
            if masked {
                self.stream
                    .read_exact(&mut mask)
                    .map_err(|e| e.to_string())?;
            }

            let mut payload = vec![0u8; len];
            self.stream
                .read_exact(&mut payload)
                .map_err(|e| e.to_string())?;

            if masked {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i & 3];
                }
            }

            match opcode {
                0x8 => return Err("CDP WebSocket closed by remote".into()),
                0x9 => {
                    // Ping -> echo payload (max 125 bytes per RFC 6455) in masked Pong
                    let pong_payload = &payload[..payload.len().min(125)];
                    let _ = self.send_masked_frame(0x8A, pong_payload);
                    continue;
                }
                0xA => continue, // Pong
                _ => {
                    assembled.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(assembled).map_err(|e| e.to_string());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn test_validate_ws_path() {
        assert!(validate_ws_path("/devtools/page/4F8A9B2C_1-0.2").is_ok());
        assert!(validate_ws_path("/devtools/browser/9e8d7c6b-5a4f").is_ok());

        for bad in [
            "",
            "/",
            "/json/list",
            "/devtools/page/",
            "/devtools/browser/",
            "/devtools/other/123",
            "/devtools/page/abc HTTP/1.1\r\nHost: evil",
            "/devtools/page/abc?token=1",
            "/devtools/page/../secret",
            "/devtools/page/a/b",
            "/devtools/page/has space",
        ] {
            assert!(
                validate_ws_path(bad).is_err(),
                "expected '{}' to be rejected",
                bad
            );
        }
    }

    #[test]
    fn test_extract_ws_path_and_target_resolution() {
        let p = extract_ws_path("ws://127.0.0.1:9222/devtools/page/TAB_42", "fallback").unwrap();
        assert_eq!(p, "/devtools/page/TAB_42");

        let fb = extract_ws_path("", "TAB_99").unwrap();
        assert_eq!(fb, "/devtools/page/TAB_99");

        assert!(extract_ws_path("ws://127.0.0.1:9222/evil\r\nX: 1", "TAB_99").is_err());

        let targets = vec![
            CdpPageTarget {
                id: "T0".into(),
                title: "Bg".into(),
                url: "https://bg.example".into(),
                target_type: "page".into(),
                ws_url: "ws://127.0.0.1/devtools/page/T0".into(),
            },
            CdpPageTarget {
                id: "T1".into(),
                title: "Fg".into(),
                url: "https://fg.example".into(),
                target_type: "page".into(),
                ws_url: "ws://127.0.0.1/devtools/page/T1".into(),
            },
        ];

        assert_eq!(
            resolve_target(&targets, "sock", Some("T1"), 0).unwrap().id,
            "T1"
        );
        assert!(resolve_target(&targets, "sock", Some("MISSING"), 0).is_err());
        assert_eq!(resolve_target(&targets, "sock", None, 0).unwrap().id, "T0");
    }

    #[test]
    fn test_ws_rejects_oversized_frame_without_oom() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _handshake_len = sock.read(&mut buf).unwrap_or(0);
            let _ = sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            );
            // Send a frame header claiming 16 MiB (exceeds 8 MiB cap)
            let mut bad_hdr = [0u8; 10];
            bad_hdr[0] = 0x81; // FIN + text
            bad_hdr[1] = 127; // 64-bit extended length
            bad_hdr[2..10].copy_from_slice(&(16u64 * 1024 * 1024).to_be_bytes());
            let _ = sock.write_all(&bad_hdr);
            let _ = sock.flush();
            // Keep socket open until client sends Close frame and shuts down (avoids Windows RST flake)
            let _ = sock.set_read_timeout(Some(Duration::from_millis(1500)));
            let mut sink = [0u8; 64];
            while sock.read(&mut sink).unwrap_or(0) > 0 {}
        });

        let mut ws = MiniWebSocket::connect(port, "/devtools/page/TEST_1").unwrap();
        let err = ws.read_text().unwrap_err();
        assert!(err.contains("exceeds 8 MiB limit"), "err={}", err);
        let _ = server.join();
    }
}
