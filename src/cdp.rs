use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::time::Duration;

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

struct ScopedForward {
    serial: String,
    port: u16,
}

impl ScopedForward {
    fn bind(serial: &str, abstract_socket: &str) -> Result<Self, String> {
        let out = Command::new("adb")
            .args([
                "-s",
                serial,
                "forward",
                "tcp:0",
                &format!("localabstract:{}", abstract_socket),
            ])
            .output()
            .map_err(|e| format!("adb forward failed: {}", e))?;
        if !out.status.success() {
            return Err(format!(
                "adb forward localabstract:{} failed: {}",
                abstract_socket,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let port = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("Invalid port from adb forward: {}", e))?;
        Ok(Self {
            serial: serial.to_string(),
            port,
        })
    }
}

impl Drop for ScopedForward {
    fn drop(&mut self) {
        let _ = Command::new("adb")
            .args([
                "-s",
                &self.serial,
                "forward",
                "--remove",
                &format!("tcp:{}", self.port),
            ])
            .output();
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
    let addr = format!("127.0.0.1:{}", port);
    let mut stream = TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_millis(800))
        .map_err(|e| format!("Connect CDP HTTP failed: {}", e))?;
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .ok();

    let req = "GET /json/list HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_string();
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;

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

pub fn evaluate_in_webview(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    js_expression: &str,
) -> Result<Value, String> {
    let fwd = ScopedForward::bind(serial, socket_name)?;
    let targets = http_get_json_targets(fwd.port)?;
    let target = targets.get(page_index).ok_or_else(|| {
        format!(
            "No WebView page at index {} on socket {}",
            page_index, socket_name
        )
    })?;

    // Extract path from ws://127.0.0.1[:port]/devtools/page/<id>
    let ws_path = extract_ws_path(&target.ws_url, &target.id);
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

pub fn extract_interactive_dom(
    serial: &str,
    socket_name: &str,
    page_index: usize,
) -> Result<(CdpPageTarget, Vec<CdpDomItem>), String> {
    let fwd = ScopedForward::bind(serial, socket_name)?;
    let targets = http_get_json_targets(fwd.port)?;
    let target = targets
        .get(page_index)
        .cloned()
        .ok_or_else(|| format!("No active page in WebView socket {}", socket_name))?;

    let ws_path = extract_ws_path(&target.ws_url, &target.id);
    let mut ws = MiniWebSocket::connect(fwd.port, &ws_path)?;

    let dom_walker_js = r#"(() => {
      const dpr = window.devicePixelRatio || 1;
      const vw = window.innerWidth;
      const vh = window.innerHeight;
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
        if (r.width < 4 || r.height < 4 || r.bottom <= 0 || r.right <= 0 || r.top >= vh || r.left >= vw) continue;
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
            Math.round(r.left * dpr),
            Math.round(r.top * dpr),
            Math.round(r.right * dpr),
            Math.round(r.bottom * dpr)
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

pub fn click_css_selector(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    selector: &str,
) -> Result<Value, String> {
    let escaped = serde_json::to_string(selector).unwrap();
    let js = format!(
        r#"(() => {{
            const el = document.querySelector({});
            if (!el) return {{ ok: false, error: "Selector not found" }};
            el.scrollIntoView({{ block: "center", inline: "center" }});
            el.click();
            return {{ ok: true, tag: el.tagName.toLowerCase(), text: (el.innerText || '').trim().slice(0, 40) }};
        }})()"#,
        escaped
    );
    evaluate_in_webview(serial, socket_name, page_index, &js)
}

pub fn fill_css_selector(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    selector: &str,
    value: &str,
) -> Result<Value, String> {
    let sel_json = serde_json::to_string(selector).unwrap();
    let val_json = serde_json::to_string(value).unwrap();
    // React / Vue / Angular compatible native value setter + InputEvent dispatch
    let js = format!(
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
    );
    evaluate_in_webview(serial, socket_name, page_index, &js)
}

fn extract_ws_path(ws_url: &str, fallback_id: &str) -> String {
    if let Some(after_scheme) = ws_url.strip_prefix("ws://")
        && let Some(slash_idx) = after_scheme.find('/')
    {
        return after_scheme[slash_idx..].to_string();
    }
    format!("/devtools/page/{}", fallback_id)
}

/// Reads an HTTP response using Content-Length when present so keep-alive Chromium DevTools
/// servers never block waiting for socket EOF.
fn read_http_response(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let mut header_end: Option<usize> = None;
    let mut content_len: Option<usize> = None;

    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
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
                        {
                            content_len = v.trim().parse::<usize>().ok();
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
                if !buf.is_empty() {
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
        let addr = format!("127.0.0.1:{}", port);
        let mut stream =
            TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_millis(800))
                .map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_millis(3000)))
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

    fn send_text(&mut self, text: &str) -> Result<(), String> {
        let payload = text.as_bytes();
        let len = payload.len();
        let mask: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

        let mut frame = Vec::with_capacity(len + 14);
        frame.push(0x81); // FIN=1, opcode=1 (text)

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
            let mut len = (hdr[1] & 0x7f) as usize;

            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| e.to_string())?;
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| e.to_string())?;
                len = u64::from_be_bytes(ext) as usize;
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
                    // Ping -> send masked Pong
                    let mut pong = vec![0x8A, 0x80, 0, 0, 0, 0];
                    pong.truncate(6);
                    let _ = self.stream.write_all(&pong);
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
