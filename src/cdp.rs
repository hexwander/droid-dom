use crate::adb::validate_serial;
use crate::adb_ops::run_adb_timeout;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

const MAX_WS_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 4096;
const MAX_HTTP_TRAILER_BYTES: usize = 64 * 1024;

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
    #[serde(default)]
    pub sensitive: bool,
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

    let body = read_http_json_body(&mut stream)?;

    let targets: Vec<CdpPageTarget> = serde_json::from_str(body.trim())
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

fn dom_walker_js_source() -> &'static str {
    r#"(() => {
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
      const sensitiveAutocomplete = new Set([
        'current-password',
        'new-password',
        'cc-number',
        'cc-csc',
        'one-time-code'
      ]);
      const isSensitiveInput = (el) => {
        const tag = el.tagName.toLowerCase();
        if (tag === 'input') {
          const t = (el.getAttribute('type') || el.type || '').toLowerCase();
          if (t === 'password') return true;
        }
        const ac = (el.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/).filter(Boolean);
        return ac.some(tok => sensitiveAutocomplete.has(tok));
      };
      const isUnique = (candidate) => {
        try { return document.querySelectorAll(candidate).length === 1; } catch (_) { return false; }
      };
      const nthSeg = (el) => {
        const tag = el.tagName.toLowerCase();
        const parent = el.parentElement;
        if (!parent) return tag;
        const siblings = Array.from(parent.children).filter(c => c.tagName === el.tagName);
        if (siblings.length <= 1) return tag;
        const idx = siblings.indexOf(el) + 1;
        return `${tag}:nth-of-type(${idx})`;
      };
      const cssPath = (el) => {
        if (el.id) {
          const byId = '#' + CSS.escape(el.id);
          if (isUnique(byId)) return byId;
        }
        const tag = el.tagName.toLowerCase();
        if (el.name) {
          const byName = `${tag}[name="${CSS.escape(el.name)}"]`;
          if (isUnique(byName)) return byName;
        }
        const parts = [];
        let cur = el;
        while (cur && cur.nodeType === 1) {
          if (cur.id) {
            const idPart = '#' + CSS.escape(cur.id);
            const candidate = parts.length ? `${idPart} > ${parts.join(' > ')}` : idPart;
            if (isUnique(candidate)) return candidate;
          }
          parts.unshift(nthSeg(cur));
          const candidate = parts.join(' > ');
          if (isUnique(candidate)) return candidate;
          cur = cur.parentElement;
        }
        return parts.join(' > ');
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
        const sensitive = isSensitiveInput(el);
        const text = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim().slice(0, 90);
        const value = sensitive ? '' : (typeof el.value === 'string' ? el.value.slice(0, 60) : '');
        out.push({
          tag: el.tagName.toLowerCase(),
          role: el.getAttribute('role') || '',
          text,
          href: el.href || '',
          value,
          placeholder: el.getAttribute('placeholder') || '',
          sensitive,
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
    })()"#
}

fn sanitize_cdp_items(items: &mut [CdpDomItem]) {
    for item in items {
        if item.sensitive {
            item.value.clear();
        }
    }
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

    let cmd = json!({
        "id": 7,
        "method": "Runtime.evaluate",
        "params": {
            "expression": dom_walker_js_source(),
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
            let mut items: Vec<CdpDomItem> =
                serde_json::from_value(arr_val).map_err(|e| format!("DOM parse error: {}", e))?;
            sanitize_cdp_items(&mut items);
            return Ok((target, items));
        }
    }
    Err("Timed out reading WebView DOM over CDP".into())
}

fn build_click_selector_js(selector: &str) -> Result<String, String> {
    let escaped = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"(() => {{
            const matches = document.querySelectorAll({});
            if (matches.length === 0) return {{ ok: false, error: "Selector not found" }};
            if (matches.length > 1) return {{ ok: false, error: "Ambiguous selector matched " + matches.length + " elements; take a fresh CDP snapshot" }};
            const el = matches[0];
            el.scrollIntoView({{ block: "center", inline: "center" }});
            el.click();
            const tag = el.tagName.toLowerCase();
            const sensitive = (tag === 'input' && (el.getAttribute('type') || el.type || '').toLowerCase() === 'password');
            return {{ ok: true, tag, text: sensitive ? '' : (el.innerText || '').trim().slice(0, 40) }};
        }})()"#,
        escaped
    ))
}

fn build_fill_selector_js(selector: &str, value: &str) -> Result<String, String> {
    let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    let val_json = serde_json::to_string(value).map_err(|e| e.to_string())?;
    // React / Vue / Angular compatible native value setter + InputEvent dispatch (never echoes filled value)
    Ok(format!(
        r#"(() => {{
            const matches = document.querySelectorAll({});
            if (matches.length === 0) return {{ ok: false, error: "Selector not found" }};
            if (matches.length > 1) return {{ ok: false, error: "Ambiguous selector matched " + matches.length + " elements; take a fresh CDP snapshot" }};
            const el = matches[0];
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
            return {{ ok: true }};
        }})()"#,
        sel_json, val_json, val_json
    ))
}

fn check_cdp_eval_result(val: &Value, default_err: &str) -> Result<(), String> {
    match val.get("ok").and_then(|v| v.as_bool()) {
        Some(true) => Ok(()),
        Some(false) => {
            let msg = val
                .get("error")
                .or_else(|| val.get("err"))
                .and_then(|v| v.as_str())
                .unwrap_or(default_err);
            Err(msg.to_string())
        }
        None => Err(format!("{}: unexpected CDP payload {}", default_err, val)),
    }
}

pub fn click_css_selector_in_target(
    serial: &str,
    socket_name: &str,
    target_id: Option<&str>,
    selector: &str,
) -> Result<String, String> {
    let js = build_click_selector_js(selector)?;
    let val = evaluate_in_target(serial, socket_name, target_id, 0, &js)?;
    check_cdp_eval_result(&val, "CDP click failed")?;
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
    check_cdp_eval_result(&val, "CDP fill failed")?;
    Ok("ok".to_string())
}

#[allow(dead_code)]
pub fn click_css_selector(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    selector: &str,
) -> Result<Value, String> {
    let js = build_click_selector_js(selector)?;
    let val = evaluate_in_target(serial, socket_name, None, page_index, &js)?;
    check_cdp_eval_result(&val, "CDP click failed")?;
    Ok(val)
}

#[allow(dead_code)]
pub fn fill_css_selector(
    serial: &str,
    socket_name: &str,
    page_index: usize,
    selector: &str,
    value: &str,
) -> Result<Value, String> {
    let js = build_fill_selector_js(selector, value)?;
    let val = evaluate_in_target(serial, socket_name, None, page_index, &js)?;
    check_cdp_eval_result(&val, "CDP fill failed")?;
    Ok(json!({ "ok": true }))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkedState {
    SizeLine,
    Data { remaining: usize },
    DataCrlf,
    Trailers,
    Done,
}

/// O(N) incremental RFC 9112 HTTP chunked transfer-coding state machine that fails fast
/// on invalid chunk size hex, bare LF, missing CRLF terminators, or oversized payloads (`X-P2-24`).
struct ChunkedDecoder {
    state: ChunkedState,
    pending: Vec<u8>,
    cursor: usize,
    decoded: Vec<u8>,
    max_body_bytes: usize,
    trailer_bytes: usize,
}

impl ChunkedDecoder {
    fn new(max_body_bytes: usize) -> Self {
        Self {
            state: ChunkedState::SizeLine,
            pending: Vec::new(),
            cursor: 0,
            decoded: Vec::new(),
            max_body_bytes,
            trailer_bytes: 0,
        }
    }

    fn feed(&mut self, incoming: &[u8]) -> Result<bool, String> {
        if self.state == ChunkedState::Done {
            return Ok(true);
        }
        if !incoming.is_empty() {
            self.pending.extend_from_slice(incoming);
        }

        loop {
            match self.state {
                ChunkedState::Done => break,
                ChunkedState::SizeLine => {
                    let avail = &self.pending[self.cursor..];
                    if avail.is_empty() {
                        break;
                    }
                    if let Some(lf) = avail.iter().position(|&b| b == b'\n')
                        && (lf == 0 || avail[lf - 1] != b'\r')
                    {
                        return Err(
                            "Malformed chunked HTTP body: bare LF in chunk size line".into()
                        );
                    }
                    if let Some(rel_crlf) = avail.windows(2).position(|w| w == b"\r\n") {
                        if rel_crlf > MAX_CHUNK_LINE_BYTES {
                            return Err(
                                "Malformed chunked HTTP body: oversized chunk size line".into()
                            );
                        }
                        let size_line = std::str::from_utf8(&avail[..rel_crlf])
                            .map_err(|e| format!("Invalid UTF-8 in HTTP chunk size line: {}", e))?;
                        let size_hex = size_line.split(';').next().unwrap_or("").trim();
                        if size_hex.is_empty() {
                            return Err("Malformed chunked HTTP body: empty chunk size".into());
                        }
                        if !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err(format!("Malformed chunked HTTP size '{}'", size_hex));
                        }
                        let chunk_size = usize::from_str_radix(size_hex, 16)
                            .map_err(|_| format!("Malformed chunked HTTP size '{}'", size_hex))?;
                        self.cursor += rel_crlf + 2;
                        if chunk_size == 0 {
                            self.state = ChunkedState::Trailers;
                        } else {
                            if self.decoded.len().saturating_add(chunk_size) > self.max_body_bytes {
                                return Err(format!(
                                    "Oversized chunked CDP HTTP body (> {} bytes)",
                                    self.max_body_bytes
                                ));
                            }
                            self.state = ChunkedState::Data {
                                remaining: chunk_size,
                            };
                        }
                    } else {
                        if let Some(cr) = avail.iter().position(|&b| b == b'\r')
                            && cr + 1 < avail.len()
                            && avail[cr + 1] != b'\n'
                        {
                            return Err(
                                "Malformed chunked HTTP body: stray CR in chunk size line".into()
                            );
                        }
                        // Fail fast on clearly invalid non-hex bytes before `\r\n` even arrives.
                        let prefix = match avail.iter().position(|&b| b == b';' || b == b'\r') {
                            Some(pos) => &avail[..pos],
                            None => avail,
                        };
                        let mut saw_hex = false;
                        let mut saw_trailing_ws = false;
                        for &b in prefix {
                            if b == b' ' || b == b'\t' {
                                if saw_hex {
                                    saw_trailing_ws = true;
                                }
                            } else if b.is_ascii_hexdigit() && !saw_trailing_ws {
                                saw_hex = true;
                            } else {
                                return Err(format!(
                                    "Malformed chunked HTTP size '{}'",
                                    String::from_utf8_lossy(prefix).trim()
                                ));
                            }
                        }
                        if avail.len() > MAX_CHUNK_LINE_BYTES {
                            return Err(
                                "Malformed chunked HTTP body: oversized chunk size line".into()
                            );
                        }
                        break;
                    }
                }
                ChunkedState::Data { remaining } => {
                    let avail = &self.pending[self.cursor..];
                    if avail.is_empty() {
                        break;
                    }
                    let take = remaining.min(avail.len());
                    self.decoded.extend_from_slice(&avail[..take]);
                    self.cursor += take;
                    if take == remaining {
                        self.state = ChunkedState::DataCrlf;
                    } else {
                        self.state = ChunkedState::Data {
                            remaining: remaining - take,
                        };
                        break;
                    }
                }
                ChunkedState::DataCrlf => {
                    let avail = &self.pending[self.cursor..];
                    if avail.is_empty() {
                        break;
                    }
                    if avail[0] != b'\r' {
                        return Err(
                            "Malformed chunked HTTP body: missing chunk trailing CRLF".into()
                        );
                    }
                    if avail.len() < 2 {
                        break;
                    }
                    if avail[1] != b'\n' {
                        return Err(
                            "Malformed chunked HTTP body: missing chunk trailing CRLF".into()
                        );
                    }
                    self.cursor += 2;
                    self.state = ChunkedState::SizeLine;
                }
                ChunkedState::Trailers => {
                    let avail = &self.pending[self.cursor..];
                    if avail.is_empty() {
                        break;
                    }
                    if let Some(lf) = avail.iter().position(|&b| b == b'\n')
                        && (lf == 0 || avail[lf - 1] != b'\r')
                    {
                        return Err("Malformed chunked HTTP body: bare LF in chunk trailers".into());
                    }
                    if let Some(rel_crlf) = avail.windows(2).position(|w| w == b"\r\n") {
                        self.cursor += rel_crlf + 2;
                        if rel_crlf == 0 {
                            self.state = ChunkedState::Done;
                            break;
                        }
                        self.trailer_bytes = self.trailer_bytes.saturating_add(rel_crlf + 2);
                        if self.trailer_bytes > MAX_HTTP_TRAILER_BYTES {
                            return Err("Oversized chunked CDP HTTP trailers".into());
                        }
                    } else {
                        if self.trailer_bytes.saturating_add(avail.len()) > MAX_HTTP_TRAILER_BYTES {
                            return Err("Oversized chunked CDP HTTP trailers".into());
                        }
                        break;
                    }
                }
            }
        }

        if self.cursor > 0 && (self.cursor == self.pending.len() || self.cursor >= 4096) {
            self.pending.drain(..self.cursor);
            self.cursor = 0;
        }

        Ok(self.state == ChunkedState::Done)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.decoded
    }
}

#[cfg(test)]
fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoder = ChunkedDecoder::new(MAX_HTTP_BODY_BYTES);
    if decoder.feed(raw)? {
        Ok(decoder.into_bytes())
    } else {
        Err("Incomplete chunked HTTP body".into())
    }
}

fn header_has_chunked_encoding(hdr_str: &str) -> bool {
    for line in hdr_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("transfer-encoding")
            && v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
        {
            return true;
        }
    }
    false
}

fn header_content_length(hdr_str: &str) -> Result<Option<usize>, String> {
    for line in hdr_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            let parsed = v
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("Invalid CDP HTTP Content-Length header '{}'", v.trim()))?;
            if parsed > MAX_HTTP_BODY_BYTES {
                return Err(format!(
                    "CDP HTTP Content-Length {} exceeds 8 MiB cap",
                    parsed
                ));
            }
            return Ok(Some(parsed));
        }
    }
    Ok(None)
}

fn parse_http_headers(hdr_bytes: &[u8]) -> Result<(bool, Option<usize>), String> {
    let hdr_str = std::str::from_utf8(hdr_bytes)
        .map_err(|e| format!("Invalid UTF-8 in CDP HTTP headers: {}", e))?;
    let status_line = hdr_str
        .lines()
        .next()
        .ok_or_else(|| "Empty HTTP status line from WebView DevTools socket".to_string())?;
    let mut status_parts = status_line.split_whitespace();
    let proto = status_parts.next().unwrap_or("");
    let code_str = status_parts.next().unwrap_or("");
    let status_code = code_str.parse::<u16>().map_err(|_| {
        format!(
            "Malformed HTTP status line from WebView DevTools socket: '{}'",
            status_line
        )
    })?;
    if !proto.starts_with("HTTP/") {
        return Err(format!(
            "Invalid HTTP response protocol from WebView DevTools socket: '{}'",
            status_line
        ));
    }
    if !(200..300).contains(&status_code) {
        return Err(format!(
            "WebView DevTools HTTP endpoint returned status {}",
            status_line
        ));
    }

    let is_chunked = header_has_chunked_encoding(hdr_str);
    let content_len = if is_chunked {
        None
    } else {
        header_content_length(hdr_str)?
    };
    Ok((is_chunked, content_len))
}

#[cfg(test)]
fn parse_http_json_body(raw: &[u8]) -> Result<String, String> {
    let Some(hdr_pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(
            "Invalid HTTP response from WebView DevTools socket (missing header terminator)".into(),
        );
    };
    let (is_chunked, content_len) = parse_http_headers(&raw[..hdr_pos])?;
    let body_bytes = &raw[hdr_pos + 4..];

    let decoded: Vec<u8> = if is_chunked {
        decode_chunked_body(body_bytes)?
    } else if let Some(c_len) = content_len {
        if body_bytes.len() < c_len {
            return Err(format!(
                "Truncated CDP HTTP body: expected {} bytes, got {}",
                c_len,
                body_bytes.len()
            ));
        }
        body_bytes[..c_len].to_vec()
    } else {
        body_bytes.to_vec()
    };

    String::from_utf8(decoded).map_err(|e| format!("Invalid UTF-8 in CDP HTTP body: {}", e))
}

/// Reads and decodes an HTTP response using Content-Length or an O(N) incremental
/// `Transfer-Encoding: chunked` state machine so keep-alive Chromium DevTools servers never
/// block waiting for socket EOF and malformed chunk syntax fails fast (`X-P2-24`).
fn read_http_json_body(stream: &mut TcpStream) -> Result<String, String> {
    let mut header_buf = Vec::with_capacity(4096);
    let mut body_buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let mut headers_parsed = false;
    let mut content_len: Option<usize> = None;
    let mut chunked_decoder: Option<ChunkedDecoder> = None;

    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let data = &chunk[..n];
                if !headers_parsed {
                    header_buf.extend_from_slice(data);
                    if let Some(pos) = header_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let (is_chunked, c_len) = parse_http_headers(&header_buf[..pos])?;
                        headers_parsed = true;
                        content_len = c_len;
                        let remainder = &header_buf[pos + 4..];
                        if is_chunked {
                            let mut dec = ChunkedDecoder::new(MAX_HTTP_BODY_BYTES);
                            let done = dec.feed(remainder)?;
                            chunked_decoder = Some(dec);
                            if done {
                                break;
                            }
                        } else {
                            if remainder.len() > MAX_HTTP_BODY_BYTES {
                                return Err(format!(
                                    "Oversized CDP HTTP response (> {} bytes)",
                                    MAX_HTTP_BODY_BYTES
                                ));
                            }
                            body_buf.extend_from_slice(remainder);
                            if let Some(expected) = content_len
                                && body_buf.len() >= expected
                            {
                                break;
                            }
                        }
                    } else if header_buf.len() > MAX_HTTP_HEADER_BYTES {
                        return Err(format!(
                            "Oversized CDP HTTP headers (> {} bytes)",
                            MAX_HTTP_HEADER_BYTES
                        ));
                    }
                } else if let Some(dec) = chunked_decoder.as_mut() {
                    if dec.feed(data)? {
                        break;
                    }
                } else {
                    if body_buf.len().saturating_add(n) > MAX_HTTP_BODY_BYTES {
                        return Err(format!(
                            "Oversized CDP HTTP response (> {} bytes)",
                            MAX_HTTP_BODY_BYTES
                        ));
                    }
                    body_buf.extend_from_slice(data);
                    if let Some(expected) = content_len
                        && body_buf.len() >= expected
                    {
                        break;
                    }
                }
            }
            Err(e) => {
                if headers_parsed
                    && content_len.is_none()
                    && chunked_decoder.is_none()
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    )
                {
                    break;
                }
                return Err(format!("CDP socket read error: {}", e));
            }
        }
    }

    if !headers_parsed {
        return Err(
            "Invalid HTTP response from WebView DevTools socket (missing header terminator)".into(),
        );
    }

    let decoded = if let Some(dec) = chunked_decoder {
        if dec.state != ChunkedState::Done {
            return Err("Incomplete chunked HTTP body: unexpected EOF".into());
        }
        dec.into_bytes()
    } else if let Some(c_len) = content_len {
        if body_buf.len() < c_len {
            return Err(format!(
                "Truncated CDP HTTP body: expected {} bytes, got {}",
                c_len,
                body_buf.len()
            ));
        }
        body_buf.truncate(c_len);
        body_buf
    } else {
        body_buf
    };

    String::from_utf8(decoded).map_err(|e| format!("Invalid UTF-8 in CDP HTTP body: {}", e))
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

            let is_control = (opcode & 0x08) != 0;
            if is_control {
                // RFC 6455 §5.5: control frames (Close/Ping/Pong) are NOT subject to the 8 MiB
                // data-message budget and must be unfragmented with payload <= 125 bytes (`X-P2-24`).
                if !fin || len_u64 > 125 {
                    self.close_with_code(1002);
                    return Err(format!(
                        "Invalid CDP WebSocket control frame (opcode=0x{:x}, fin={}, len={})",
                        opcode, fin, len_u64
                    ));
                }
            } else {
                // Cap incoming data frame and assembled message size at 8 MiB BEFORE allocating (`TECH-P2-02`)
                if len_u64 > MAX_WS_FRAME_BYTES as u64 {
                    self.close_with_code(1009);
                    return Err(format!(
                        "CDP WebSocket frame size {} exceeds 8 MiB limit; closed connection",
                        len_u64
                    ));
                }
                if assembled.len().saturating_add(len_u64 as usize) > MAX_WS_FRAME_BYTES {
                    self.close_with_code(1009);
                    return Err(format!(
                        "CDP WebSocket assembled message exceeds 8 MiB limit ({} bytes); closed connection",
                        assembled.len().saturating_add(len_u64 as usize)
                    ));
                }
            }
            let len = len_u64 as usize;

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
                    let _ = self.send_masked_frame(0x8A, &payload);
                    continue;
                }
                0xA => continue, // Pong
                c if (c & 0x08) != 0 => {
                    self.close_with_code(1002);
                    return Err(format!(
                        "Unsupported CDP WebSocket control opcode 0x{:x}",
                        c
                    ));
                }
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

    #[test]
    fn test_cdp_chunked_http_decoding_and_inverted_brackets_safety() {
        // Multi-chunk Transfer-Encoding: chunked JSON response (with chunk extension & trailer)
        let part1 = b"[{\"id\":\"P1\",\"title\":\"Login\",";
        let part2 = b"\"url\":\"https://example.com\",\"type\":\"page\",\"webSocketDebuggerUrl\":\"ws://127.0.0.1/devtools/page/P1\"}]";
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        raw.extend_from_slice(format!("{:x};ext=1\r\n", part1.len()).as_bytes());
        raw.extend_from_slice(part1);
        raw.extend_from_slice(b"\r\n");
        raw.extend_from_slice(format!("{:x}\r\n", part2.len()).as_bytes());
        raw.extend_from_slice(part2);
        raw.extend_from_slice(b"\r\n0\r\nX-Trailer: ok\r\n\r\n");

        let body = parse_http_json_body(&raw).unwrap();
        let targets: Vec<CdpPageTarget> = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "P1");

        // Inverted brackets `][` must NEVER panic (P2-06)
        let inverted = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n][}{";
        let inv_body = parse_http_json_body(inverted).unwrap();
        assert_eq!(inv_body, "][}{");
        assert!(serde_json::from_str::<Vec<CdpPageTarget>>(&inv_body).is_err());

        // Non-2xx status rejected cleanly even with inverted brackets
        let err_resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n][";
        assert!(parse_http_json_body(err_resp).is_err());

        // Live loopback chunked HTTP server test via http_get_json_targets
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let resp_bytes = raw.clone();
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf);
            let _ = sock.write_all(&resp_bytes);
            let _ = sock.flush();
        });
        let live_targets = http_get_json_targets(port).unwrap();
        assert_eq!(live_targets.len(), 1);
        assert_eq!(live_targets[0].id, "P1");
        let _ = srv.join();
    }

    #[test]
    fn test_cdp_password_redaction_and_unique_selector_scripts() {
        let walker = dom_walker_js_source();
        for token in [
            "password",
            "current-password",
            "new-password",
            "cc-number",
            "cc-csc",
            "one-time-code",
            "sensitive",
            "querySelectorAll(candidate).length === 1",
            ":nth-of-type(",
        ] {
            assert!(
                walker.contains(token),
                "dom_walker_js missing expected guard '{}'",
                token
            );
        }

        // Defense-in-depth Rust sanitizer clears any value on sensitive items
        let mut items = vec![
            CdpDomItem {
                tag: "input".into(),
                role: String::new(),
                text: String::new(),
                href: String::new(),
                value: "leak-me-not".into(),
                placeholder: "Password".into(),
                sensitive: true,
                selector: "#pwd".into(),
                rect: [0, 0, 100, 40],
            },
            CdpDomItem {
                tag: "input".into(),
                role: String::new(),
                text: String::new(),
                href: String::new(),
                value: "alice@example.com".into(),
                placeholder: "Email".into(),
                sensitive: false,
                selector: "#email".into(),
                rect: [0, 50, 100, 90],
            },
        ];
        sanitize_cdp_items(&mut items);
        assert!(items[0].value.is_empty());
        assert_eq!(items[1].value, "alice@example.com");

        // Fill script must reject ambiguous multi-match selectors and NEVER echo filled value
        let fill_js = build_fill_selector_js("input[name=\"pwd\"]", "s3cr3t").unwrap();
        assert!(fill_js.contains("document.querySelectorAll"));
        assert!(fill_js.contains("matches.length > 1"));
        assert!(fill_js.contains("return { ok: true };"));
        assert!(!fill_js.contains("value: el.value"));

        // Click script must reject ambiguous multi-match selectors
        let click_js = build_click_selector_js("input[name=\"choice\"]").unwrap();
        assert!(click_js.contains("document.querySelectorAll"));
        assert!(click_js.contains("matches.length > 1"));

        // Eval result checker rejects ok:false cleanly
        assert!(check_cdp_eval_result(&json!({ "ok": true }), "fail").is_ok());
        let ambig_err = check_cdp_eval_result(
            &json!({ "ok": false, "error": "Ambiguous selector matched 3 elements" }),
            "fail",
        )
        .unwrap_err();
        assert!(ambig_err.contains("Ambiguous selector"));
    }

    #[test]
    fn test_x_p2_24_incremental_chunked_decoder_and_fail_fast() {
        // 1. Byte-by-byte streaming decode with chunk extension and multi-line trailers
        let stream_bytes = b"5;ext=abc\r\nhello\r\n6\r\n world\r\n0\r\nX-A: 1\r\nX-B: 2\r\n\r\n";
        let mut dec = ChunkedDecoder::new(MAX_HTTP_BODY_BYTES);
        for (i, &b) in stream_bytes.iter().enumerate() {
            let done = dec.feed(&[b]).unwrap();
            if i + 1 < stream_bytes.len() {
                assert!(!done, "finished prematurely at byte {}", i);
            } else {
                assert!(done, "expected done on final byte");
            }
        }
        assert_eq!(dec.into_bytes(), b"hello world");

        // 2. Syntax errors fail fast immediately
        assert!(
            ChunkedDecoder::new(MAX_HTTP_BODY_BYTES)
                .feed(b"ZZZ\r\n")
                .is_err()
        );
        assert!(
            ChunkedDecoder::new(MAX_HTTP_BODY_BYTES)
                .feed(b"3\r\nabcXX")
                .is_err()
        );
        assert!(
            ChunkedDecoder::new(MAX_HTTP_BODY_BYTES)
                .feed(b"3\nabc\r\n")
                .is_err()
        );
        assert!(
            ChunkedDecoder::new(4)
                .feed(b"5\r\n12345\r\n0\r\n\r\n")
                .is_err()
        );

        // 3. Live socket fails fast on invalid chunk hex instead of waiting for 1500ms socket timeout
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf);
            let _ =
                sock.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nNOTHEX\r\n");
            let _ = sock.flush();
            // Keep socket open to prove client fails fast rather than waiting for EOF/timeout
            thread::sleep(Duration::from_millis(600));
        });
        let t0 = std::time::Instant::now();
        let err = http_get_json_targets(port).unwrap_err();
        assert!(err.contains("Malformed chunked"), "err={}", err);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "bad chunk syntax did not fail fast: {:?}",
            t0.elapsed()
        );
        let _ = srv.join();
    }

    #[test]
    fn test_x_p2_24_ws_interleaved_ping_pong_outside_8mib_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf);
            sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();

            let first_len = MAX_WS_FRAME_BYTES - 16;
            // Fragment 1: FIN=0, opcode=0x1 (text), 64-bit length = 8 MiB - 16
            let mut f1_hdr = [0u8; 10];
            f1_hdr[0] = 0x01;
            f1_hdr[1] = 127;
            f1_hdr[2..10].copy_from_slice(&(first_len as u64).to_be_bytes());
            sock.write_all(&f1_hdr).unwrap();
            let chunk = vec![b'a'; 64 * 1024];
            let mut rem = first_len;
            while rem > 0 {
                let n = rem.min(chunk.len());
                sock.write_all(&chunk[..n]).unwrap();
                rem -= n;
            }

            // Interleaved Ping control frame (32 bytes — would exceed 8 MiB if counted toward data!)
            let ping_payload = b"0123456789abcdef0123456789abcdef";
            let mut ping_frame = Vec::with_capacity(2 + ping_payload.len());
            ping_frame.push(0x89); // FIN + Ping
            ping_frame.push(ping_payload.len() as u8);
            ping_frame.extend_from_slice(ping_payload);
            sock.write_all(&ping_frame).unwrap();

            // Interleaved Pong control frame (32 bytes)
            let mut pong_frame = Vec::with_capacity(2 + ping_payload.len());
            pong_frame.push(0x8A); // FIN + Pong
            pong_frame.push(ping_payload.len() as u8);
            pong_frame.extend_from_slice(ping_payload);
            sock.write_all(&pong_frame).unwrap();

            // Final continuation fragment: FIN=1, opcode=0x0, length=16 -> total exactly 8 MiB
            let mut f2 = Vec::with_capacity(18);
            f2.push(0x80);
            f2.push(16);
            f2.extend_from_slice(&[b'b'; 16]);
            sock.write_all(&f2).unwrap();
            sock.flush().unwrap();

            // Verify client sent masked Pong echoing ping_payload (NOT Close 1009!)
            let mut hdr = [0u8; 2];
            sock.read_exact(&mut hdr).unwrap();
            assert_eq!(hdr[0], 0x8A, "expected Pong opcode 0x8A");
            assert_eq!(hdr[1], 0x80 | (ping_payload.len() as u8));
            let mut mask = [0u8; 4];
            sock.read_exact(&mut mask).unwrap();
            let mut echoed = vec![0u8; ping_payload.len()];
            sock.read_exact(&mut echoed).unwrap();
            for (i, b) in echoed.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
            assert_eq!(echoed.as_slice(), ping_payload);
        });

        let mut ws = MiniWebSocket::connect(port, "/devtools/page/PING_8M").unwrap();
        let msg = ws.read_text().unwrap();
        assert_eq!(msg.len(), MAX_WS_FRAME_BYTES);
        assert!(msg.ends_with("bbbbbbbbbbbbbbbb"));
        server.join().unwrap();
    }
}
