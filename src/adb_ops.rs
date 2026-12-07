use crate::adb::{
    DaemonClient, PrivilegeMode, atomic_write_file, check_agent_ok, list_online_serials,
    resolve_serial, sanitize_serial_for_filename, validate_serial,
};
use serde_json::Value;
use std::env;
use std::io::Read;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const B64_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const DEFAULT_ADB_PIPE_LIMIT_BYTES: usize = 4 * 1024 * 1024;
const SCREENCAP_PIPE_LIMIT_BYTES: usize = 16 * 1024 * 1024;
const HANDOFF_NOTIFICATION_TAG: &str = "droiddom_handoff";

pub(crate) struct AdbRawOutput {
    pub status_code: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_CHARS[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_CHARS[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_CHARS[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut lut = [255u8; 256];
    for (i, &c) in B64_CHARS.iter().enumerate() {
        lut[c as usize] = i as u8;
    }
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let v0 = lut[chunk[0] as usize];
        let v1 = lut[chunk[1] as usize];
        if v0 == 255 || v1 == 255 {
            return Err("Invalid base64 character".into());
        }
        out.push((v0 << 2) | (v1 >> 4));
        if chunk.len() > 2 {
            let v2 = lut[chunk[2] as usize];
            if v2 == 255 {
                return Err("Invalid base64 character".into());
            }
            out.push(((v1 & 0x0F) << 4) | (v2 >> 2));
            if chunk.len() > 3 {
                let v3 = lut[chunk[3] as usize];
                if v3 == 255 {
                    return Err("Invalid base64 character".into());
                }
                out.push(((v2 & 0x03) << 6) | v3);
            }
        }
    }
    Ok(out)
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Validates an Android application package name (`^[A-Za-z0-9_]+(\.[A-Za-z0-9_]+)+$`).
pub fn validate_android_package(pkg: &str) -> Result<(), String> {
    if pkg.is_empty() || pkg.len() > 255 {
        return Err(format!(
            "Invalid Android package name '{}': must be 1..=255 characters",
            pkg
        ));
    }
    let segments: Vec<&str> = pkg.split('.').collect();
    if segments.len() < 2 {
        return Err(format!(
            "Invalid Android package name '{}': expected dot-separated segments (e.g. com.example.app)",
            pkg
        ));
    }
    for seg in segments {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(format!(
                "Invalid Android package name '{}': only [A-Za-z0-9_.] characters are allowed",
                pkg
            ));
        }
    }
    Ok(())
}

/// Rejects dangerous root/system/storage paths, traversal (`..`), quotes, and shell metacharacters.
pub fn validate_safe_rm_path(remote_path: &str) -> Result<(), String> {
    if remote_path.is_empty() || remote_path.trim() != remote_path {
        return Err(
            "Refusing `file rm`: path must be non-empty without surrounding whitespace".into(),
        );
    }
    if !remote_path.starts_with('/') {
        return Err(format!(
            "Refusing `file rm` on relative path '{}': must be an absolute device path",
            remote_path
        ));
    }
    if remote_path.contains("..") {
        return Err(format!(
            "Refusing `file rm` on '{}': path traversal (`..`) is not allowed",
            remote_path
        ));
    }
    let has_forbidden_char = remote_path.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\'' | '"'
                    | '`'
                    | '$'
                    | ';'
                    | '|'
                    | '&'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '\\'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '~'
            )
    });
    if has_forbidden_char {
        return Err(format!(
            "Refusing `file rm` on '{}': quotes, globs, or shell metacharacters are not allowed",
            remote_path
        ));
    }

    // Collapse repeated slashes and strip trailing slashes for exact directory checks.
    let mut normalized = String::with_capacity(remote_path.len());
    let mut prev_slash = false;
    for ch in remote_path.chars() {
        if ch == '/' {
            if !prev_slash {
                normalized.push('/');
            }
            prev_slash = true;
        } else {
            normalized.push(ch);
            prev_slash = false;
        }
    }
    let trimmed = if normalized.len() > 1 {
        normalized.trim_end_matches('/')
    } else {
        normalized.as_str()
    };

    const BLOCKED_EXACT: &[&str] = &[
        "/",
        "/sdcard",
        "/storage",
        "/storage/emulated",
        "/storage/emulated/0",
        "/storage/self",
        "/storage/self/primary",
        "/mnt",
        "/mnt/sdcard",
        "/data",
        "/data/local",
        "/data/local/tmp",
        "/system",
        "/vendor",
        "/product",
        "/system_ext",
        "/odm",
        "/apex",
        "/proc",
        "/sys",
        "/dev",
        "/etc",
        "/bin",
        "/sbin",
        "/root",
        "/cache",
        "/oem",
        "/metadata",
        "/efs",
        "/persist",
    ];
    if BLOCKED_EXACT.contains(&trimmed) {
        return Err(format!(
            "Refusing `file rm` on protected directory '{}'",
            remote_path
        ));
    }

    const BLOCKED_PREFIXES: &[&str] = &[
        "/system/",
        "/vendor/",
        "/product/",
        "/system_ext/",
        "/odm/",
        "/apex/",
        "/proc/",
        "/sys/",
        "/dev/",
        "/etc/",
    ];
    if BLOCKED_PREFIXES.iter().any(|pfx| trimmed.starts_with(pfx)) {
        return Err(format!(
            "Refusing `file rm` inside protected system hierarchy '{}'",
            remote_path
        ));
    }

    Ok(())
}

fn validate_no_option_injection(arg: &str, label: &str) -> Result<(), String> {
    if arg.is_empty() {
        return Err(format!("{} must not be empty", label));
    }
    if arg.starts_with('-') {
        return Err(format!(
            "Invalid {} '{}': leading '-' is disallowed (prefix relative local paths with './')",
            label, arg
        ));
    }
    if arg.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err(format!(
            "Invalid {}: control characters are not allowed",
            label
        ));
    }
    Ok(())
}

/// Returns `true` when an ADB serial uses a wireless transport (`host:port`, `[ipv6]:port`, or Android 11+ mDNS `._tcp`).
pub fn is_wireless_serial(serial: &str) -> bool {
    let trimmed = serial.trim();
    trimmed.contains(':') || trimmed.contains("._tcp")
}

fn validate_wifi_port(port_str: &str, raw_endpoint: &str) -> Result<u16, String> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': port must be an integer in 1..=65535",
            raw_endpoint
        ));
    }
    let port = port_str.parse::<u16>().map_err(|_| {
        format!(
            "Invalid Wi-Fi ADB endpoint '{}': port must be between 1 and 65535",
            raw_endpoint
        )
    })?;
    if port == 0 {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': port must be between 1 and 65535",
            raw_endpoint
        ));
    }
    Ok(port)
}

fn validate_wifi_host(host: &str, raw_endpoint: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': host must be 1..=253 characters",
            raw_endpoint
        ));
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': malformed host '{}'",
            raw_endpoint, host
        ));
    }
    let labels: Vec<&str> = host.split('.').collect();
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!(
                "Invalid Wi-Fi ADB endpoint '{}': invalid host '{}'",
                raw_endpoint, host
            ));
        }
    }
    if labels.iter().all(|l| l.bytes().all(|b| b.is_ascii_digit()))
        && host.parse::<Ipv4Addr>().is_err()
    {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': invalid IPv4 address '{}'",
            raw_endpoint, host
        ));
    }
    Ok(())
}

fn validate_wifi_endpoint(host_port: &str) -> Result<String, String> {
    let trimmed = host_port.trim();
    validate_no_option_injection(trimmed, "Wi-Fi endpoint")?;
    if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': whitespace is not allowed",
            host_port
        ));
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((addr, port_str)) = rest.split_once("]:") else {
            return Err(format!(
                "Invalid Wi-Fi ADB endpoint '{}': bracketed IPv6 must use [ipv6]:port",
                host_port
            ));
        };
        if addr.parse::<Ipv6Addr>().is_err() {
            return Err(format!(
                "Invalid Wi-Fi ADB endpoint '{}': invalid IPv6 address '[{}]'",
                host_port, addr
            ));
        }
        let _ = validate_wifi_port(port_str, host_port)?;
        return Ok(trimmed.to_string());
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': unexpected brackets in host:port",
            host_port
        ));
    }
    let Some((host, port_str)) = trimmed.split_once(':') else {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': missing ':port' (e.g. 192.168.1.5:5555)",
            host_port
        ));
    };
    if port_str.contains(':') {
        return Err(format!(
            "Invalid Wi-Fi ADB endpoint '{}': expected host:port (wrap IPv6 addresses in brackets like [::1]:5555)",
            host_port
        ));
    }
    validate_wifi_host(host, host_port)?;
    let _ = validate_wifi_port(port_str, host_port)?;
    Ok(trimmed.to_string())
}

fn validate_wifi_pairing_code(code: &str) -> Result<String, String> {
    let trimmed = code.trim();
    validate_no_option_injection(trimmed, "pairing code")?;
    if trimmed.len() != 6 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "Invalid Wi-Fi ADB pairing code '{}': expected a 6-digit numeric code (e.g. 482910)",
            code
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_wifi_disconnect_target(target: &str) -> Result<String, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(
            "Wi-Fi disconnect requires a target endpoint (e.g. 192.168.1.5:5555) or wireless serial; use explicit disconnect-all to disconnect every wireless device."
                .into(),
        );
    }
    validate_no_option_injection(trimmed, "Wi-Fi disconnect target")?;
    if !is_wireless_serial(trimmed) {
        return Err(format!(
            "Refusing Wi-Fi disconnect on non-wireless serial '{}': expected host:port (e.g. 192.168.1.5:5555) or wireless mDNS serial",
            target
        ));
    }
    if trimmed.contains(':') {
        return validate_wifi_endpoint(trimmed);
    }
    validate_serial(trimmed)?;
    Ok(trimmed.to_string())
}

fn ensure_usb_serial_for_wifi_enable(serial: &str) -> Result<(), String> {
    if is_wireless_serial(serial) {
        return Err(format!(
            "Device '{}' is already connected over wireless ADB; USB -> Wi-Fi enable only applies to USB-connected devices.",
            serial
        ));
    }
    Ok(())
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(i64, i64)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() >= 24 && &bytes[..8] == PNG_SIG && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as i64;
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as i64;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

fn query_display_geometry(client: &mut DaemonClient) -> (u32, u32, i32) {
    if let Ok(raw) = client.request_with_timeout("info", 3000)
        && let Ok(v) = serde_json::from_str::<Value>(&raw)
    {
        let pw = v
            .get("screenW")
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let ph = v
            .get("screenH")
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let rot = v.get("rotation").and_then(|x| x.as_i64()).unwrap_or(0) as i32;
        return (pw, ph, rot);
    }
    (0, 0, 0)
}

pub struct ScreenshotResult {
    pub path: PathBuf,
    pub mime: String,
    pub base64_data: String,
    pub width: i64,
    pub height: i64,
    pub orig_width: i64,
    pub orig_height: i64,
    pub phys_w: u32,
    pub phys_h: u32,
    pub rotation: i32,
    pub elapsed_ms: f64,
}

/// Captures an in-memory screenshot via the resident micro-agent (`~35-55ms`), with `adb exec-out screencap -p` fallback.
pub fn capture_screenshot(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    out_path: Option<&Path>,
    max_width: i32,
    quality: i32,
    png: bool,
) -> Result<ScreenshotResult, String> {
    let t0 = Instant::now();
    let mut client = DaemonClient::connect_or_spawn(serial_opt, privilege)?;
    let serial = client.serial.clone();
    let safe_serial = sanitize_serial_for_filename(&serial);

    let use_png = png
        || out_path
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .map(|s| s.eq_ignore_ascii_case("png"))
            .unwrap_or(false);
    let cmd = format!(
        "screenshot\t{}\t{}\t{}",
        max_width,
        quality,
        if use_png { 1 } else { 0 }
    );

    if let Ok(resp) = client.request_with_timeout(&cmd, 10_000)
        && let Ok(val) = check_agent_ok(&resp)
    {
        let b64 = val
            .get("data")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mime = val
            .get("mime")
            .and_then(|v| v.as_str())
            .unwrap_or(if use_png { "image/png" } else { "image/jpeg" })
            .to_string();
        let raw_bytes = base64_decode(&b64)?;
        let ext = if mime.contains("png") { "png" } else { "jpg" };
        let target_path = out_path.map(|p| p.to_path_buf()).unwrap_or_else(|| {
            env::temp_dir().join(format!("droiddom_shot_{}.{}", safe_serial, ext))
        });
        atomic_write_file(&target_path, &raw_bytes)?;

        let width = val.get("w").and_then(|v| v.as_i64()).unwrap_or(0);
        let height = val.get("h").and_then(|v| v.as_i64()).unwrap_or(0);
        let orig_width = val.get("origW").and_then(|v| v.as_i64()).unwrap_or(0);
        let orig_height = val.get("origH").and_then(|v| v.as_i64()).unwrap_or(0);

        let mut phys_w = val
            .get("physW")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let mut phys_h = val
            .get("physH")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let mut rotation = val
            .get("rotation")
            .and_then(|v| v.as_i64())
            .map(|r| r as i32);

        if phys_w == 0 || phys_h == 0 || rotation.is_none() {
            let (info_w, info_h, info_rot) = query_display_geometry(&mut client);
            if phys_w == 0 {
                phys_w = if info_w > 0 {
                    info_w
                } else {
                    u32::try_from(orig_width.max(0)).unwrap_or(0)
                };
            }
            if phys_h == 0 {
                phys_h = if info_h > 0 {
                    info_h
                } else {
                    u32::try_from(orig_height.max(0)).unwrap_or(0)
                };
            }
            if rotation.is_none() {
                rotation = Some(info_rot);
            }
        }

        return Ok(ScreenshotResult {
            path: target_path,
            mime,
            base64_data: b64,
            width,
            height,
            orig_width,
            orig_height,
            phys_w,
            phys_h,
            rotation: rotation.unwrap_or(0),
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    // Fallback: timed `adb exec-out screencap -p` (safe against pipe deadlocks & hangs)
    let raw = run_adb_raw_timeout_with_limit(
        &["-s", &serial, "exec-out", "screencap", "-p"],
        12_000,
        SCREENCAP_PIPE_LIMIT_BYTES,
    )?;
    if !raw.success || raw.stdout.len() < 64 {
        return Err(
            "Both UiAutomation.takeScreenshot and screencap failed (check FLAG_SECURE or screen state)"
                .into(),
        );
    }
    let target_path = out_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| env::temp_dir().join(format!("droiddom_shot_{}.png", safe_serial)));
    atomic_write_file(&target_path, &raw.stdout)?;
    let b64 = base64_encode(&raw.stdout);
    let (png_w, png_h) = parse_png_dimensions(&raw.stdout).unwrap_or((0, 0));
    let (info_w, info_h, info_rot) = query_display_geometry(&mut client);
    let phys_w = if info_w > 0 {
        info_w
    } else {
        u32::try_from(png_w.max(0)).unwrap_or(0)
    };
    let phys_h = if info_h > 0 {
        info_h
    } else {
        u32::try_from(png_h.max(0)).unwrap_or(0)
    };

    Ok(ScreenshotResult {
        path: target_path,
        mime: "image/png".into(),
        base64_data: b64,
        width: png_w,
        height: png_h,
        orig_width: png_w,
        orig_height: png_h,
        phys_w,
        phys_h,
        rotation: info_rot,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

pub fn clipboard_get(serial_opt: Option<&str>, privilege: PrivilegeMode) -> Result<String, String> {
    let mut client = DaemonClient::connect_or_spawn(serial_opt, privilege)?;
    let resp = client.request_with_timeout("clip_get", 5000)?;
    let val = check_agent_ok(&resp)?;
    Ok(val
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

pub fn clipboard_set(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    text: &str,
) -> Result<String, String> {
    let mut client = DaemonClient::connect_or_spawn(serial_opt, privilege)?;
    let b64 = base64_encode(text.as_bytes());
    let resp = client.request_with_timeout(&format!("clip_set\t{}", b64), 5000)?;
    let _ = check_agent_ok(&resp)?;
    Ok(format!(
        "Clipboard updated ({} chars)",
        text.chars().count()
    ))
}

fn format_handoff_notification_body(reason: &str) -> String {
    let clean_reason: String = reason
        .replace(['\r', '\n', '\t'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let base = if clean_reason.is_empty() {
        "Agent needs your input"
    } else {
        clean_reason.as_str()
    };
    let suffix = " (when done: tap Resume in overlay or run `droiddom resume`)";
    if base.to_ascii_lowercase().contains("droiddom resume") {
        base.chars().take(180).collect()
    } else {
        let max_base = 180usize.saturating_sub(suffix.len());
        let clipped: String = base.chars().take(max_base).collect();
        format!("{}{}", clipped, suffix)
    }
}

/// Posts a visible Android status-bar notification so the human operator knows a handoff awaits them.
pub fn post_android_handoff_notification(serial: &str, reason: &str) -> bool {
    if validate_serial(serial).is_err() {
        return false;
    }
    let body = format_handoff_notification_body(reason);
    let shell_cmd = format!(
        "cmd notification post -t 'DroidDOM Handoff' '{}' {}",
        HANDOFF_NOTIFICATION_TAG,
        shell_single_quote(&body)
    );
    run_adb_timeout(&["-s", serial, "shell", &shell_cmd], 2500).is_ok()
}

/// Best-effort cancels the Android handoff status-bar notification posted for this device (`R2-P1-13`).
pub fn cancel_android_handoff_notification(serial: &str) {
    if validate_serial(serial).is_err() {
        return;
    }
    let shell_cmd = format!("cmd notification cancel '{}'", HANDOFF_NOTIFICATION_TAG);
    let _ = run_adb_timeout(&["-s", serial, "shell", &shell_cmd], 2000);
}

fn read_pipe_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let take = (max_bytes - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                }
                // Always continue draining remaining bytes so the child process never deadlocks on a full pipe.
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

/// Prevents Windows from flashing a console window when spawning background CLI tools (`adb`, etc.).
pub fn apply_no_window(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

pub(crate) fn run_adb_raw_timeout(args: &[&str], timeout_ms: u64) -> Result<AdbRawOutput, String> {
    run_adb_raw_timeout_with_limit(args, timeout_ms, DEFAULT_ADB_PIPE_LIMIT_BYTES)
}

pub(crate) fn run_adb_raw_timeout_with_limit(
    args: &[&str],
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<AdbRawOutput, String> {
    let mut cmd = Command::new("adb");
    apply_no_window(&mut cmd);
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "ADB binary (`adb`) not found in PATH. Install Android Platform-Tools and ensure `adb` is on PATH."
                    .to_string()
            } else {
                format!("Failed spawning adb: {}", e)
            }
        })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = thread::spawn(move || {
        stdout_pipe
            .map(|p| read_pipe_bounded(p, max_bytes))
            .unwrap_or_default()
    });
    let stderr_handle = thread::spawn(move || {
        stderr_pipe
            .map(|p| read_pipe_bounded(p, max_bytes))
            .unwrap_or_default()
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("ADB command timed out after {} ms", timeout_ms));
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();

    Ok(AdbRawOutput {
        status_code: status.code(),
        success: status.success(),
        stdout,
        stderr,
    })
}

pub fn run_adb_timeout(args: &[&str], timeout_ms: u64) -> Result<String, String> {
    let raw = run_adb_raw_timeout(args, timeout_ms)?;
    let stdout = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&raw.stderr).trim().to_string();
    if !raw.success {
        let detail = match (stdout.is_empty(), stderr.is_empty()) {
            (false, false) => format!("{} ({})", stderr, stdout),
            (false, true) => stdout,
            (true, false) => stderr,
            (true, true) => format!(
                "adb exited with status {}",
                raw.status_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
        };
        return Err(detail);
    }
    Ok(if stdout.is_empty() { stderr } else { stdout })
}

pub fn app_list(
    serial_opt: Option<&str>,
    scope: &str,
    filter: Option<&str>,
) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let pm_cmd = match scope {
        "all" => "pm list packages",
        "system" => "pm list packages -s",
        _ => "pm list packages -3",
    };
    let raw = run_adb_timeout(&["-s", &serial, "shell", pm_cmd], 8000)?;
    let needle = filter.unwrap_or("").trim().to_ascii_lowercase();
    let mut pkgs: Vec<&str> = raw
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .filter(|p| needle.is_empty() || p.to_ascii_lowercase().contains(&needle))
        .collect();
    pkgs.sort_unstable();
    Ok(format!(
        "[Installed {} packages ({})]:\n{}",
        pkgs.len(),
        scope,
        pkgs.join("\n")
    ))
}

pub fn app_current(serial_opt: Option<&str>) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    if let Ok(raw) = run_adb_timeout(
        &[
            "-s",
            &serial,
            "shell",
            "dumpsys activity activities | grep -E 'topResumedActivity|ResumedActivity|mResumedActivity' | head -n 4 || true",
        ],
        5000,
    ) && !raw.trim().is_empty()
    {
        return Ok(raw);
    }
    run_adb_timeout(
        &[
            "-s",
            &serial,
            "shell",
            "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp' || true",
        ],
        5000,
    )
}

pub fn app_info(serial_opt: Option<&str>, pkg: &str) -> Result<String, String> {
    validate_android_package(pkg)?;
    let serial = resolve_serial(serial_opt)?;
    let quoted = shell_single_quote(pkg);
    run_adb_timeout(
        &[
            "-s",
            &serial,
            "shell",
            &format!(
                "dumpsys package {} | grep -E 'versionName=|versionCode=|codePath=|userId=|targetSdk=|firstInstallTime=|lastUpdateTime=' | head -n 16 || true",
                quoted
            ),
        ],
        6000,
    )
}

pub fn app_stop(serial_opt: Option<&str>, pkg: &str) -> Result<String, String> {
    validate_android_package(pkg)?;
    let serial = resolve_serial(serial_opt)?;
    let quoted = shell_single_quote(pkg);
    let _ = run_adb_timeout(
        &["-s", &serial, "shell", &format!("am force-stop {}", quoted)],
        5000,
    )?;
    Ok(format!("Force-stopped {}", pkg))
}

pub fn app_clear(serial_opt: Option<&str>, pkg: &str) -> Result<String, String> {
    validate_android_package(pkg)?;
    let serial = resolve_serial(serial_opt)?;
    let quoted = shell_single_quote(pkg);
    let out = run_adb_timeout(
        &["-s", &serial, "shell", &format!("pm clear {}", quoted)],
        8000,
    )?;
    if out.to_ascii_lowercase().contains("failed") {
        return Err(format!("Failed clearing {}: {}", pkg, out));
    }
    Ok(format!("Cleared {}: {}", pkg, out))
}

pub fn app_install(serial_opt: Option<&str>, apk_path: &str) -> Result<String, String> {
    validate_no_option_injection(apk_path, "APK path")?;
    let serial = resolve_serial(serial_opt)?;
    run_adb_timeout(&["-s", &serial, "install", "-r", "-g", apk_path], 60_000)
}

pub fn app_uninstall(
    serial_opt: Option<&str>,
    pkg: &str,
    keep_data: bool,
) -> Result<String, String> {
    validate_android_package(pkg)?;
    let serial = resolve_serial(serial_opt)?;
    let out = if keep_data {
        let quoted = shell_single_quote(pkg);
        run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                &format!("pm uninstall -k {}", quoted),
            ],
            15_000,
        )?
    } else {
        run_adb_timeout(&["-s", &serial, "uninstall", pkg], 15_000)?
    };
    if out.to_ascii_lowercase().contains("failure") {
        return Err(format!("Uninstall failed for {}: {}", pkg, out));
    }
    Ok(out)
}

pub fn file_push(
    serial_opt: Option<&str>,
    local_path: &str,
    remote_opt: Option<&str>,
) -> Result<String, String> {
    validate_no_option_injection(local_path, "local_path")?;
    let serial = resolve_serial(serial_opt)?;
    let src = Path::new(local_path);
    if !src.exists() {
        return Err(format!("Local file does not exist: {}", local_path));
    }
    let file_name = src
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload.bin");

    let remote_dest = match remote_opt.map(|s| s.trim()) {
        None | Some("") | Some("gallery") | Some("pictures") | Some("dcim") => {
            format!("/sdcard/Pictures/{}", file_name)
        }
        Some(dir) if dir.ends_with('/') => format!("{}{}", dir, file_name),
        Some(exact) => exact.to_string(),
    };
    validate_no_option_injection(&remote_dest, "remote_path")?;

    let out = run_adb_timeout(&["-s", &serial, "push", local_path, &remote_dest], 45_000)?;

    // Auto-trigger Android MediaScanner broadcast for media files so Gallery / Xianyu / Xiaohongshu / WeChat see them!
    let lower = remote_dest.to_ascii_lowercase();
    let is_media = [
        ".png", ".jpg", ".jpeg", ".webp", ".gif", ".mp4", ".mov", ".mp3",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext));
    if is_media {
        let uri_arg = shell_single_quote(&format!("file://{}", remote_dest));
        let _ = run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                &format!(
                    "am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d {} >/dev/null 2>&1 || true",
                    uri_arg
                ),
            ],
            4000,
        );
    }

    Ok(format!(
        "Pushed -> {}{} ({})",
        remote_dest,
        if is_media {
            " [MediaScanner refreshed]"
        } else {
            ""
        },
        out.lines().last().unwrap_or("OK")
    ))
}

pub fn file_pull(
    serial_opt: Option<&str>,
    remote_path: &str,
    local_opt: Option<&str>,
) -> Result<String, String> {
    validate_no_option_injection(remote_path, "remote_path")?;
    let local_dest = local_opt.unwrap_or(".");
    validate_no_option_injection(local_dest, "local_path")?;
    let serial = resolve_serial(serial_opt)?;
    let out = run_adb_timeout(&["-s", &serial, "pull", remote_path, local_dest], 45_000)?;
    Ok(format!(
        "Pulled {} -> {} ({})",
        remote_path,
        local_dest,
        out.lines().last().unwrap_or("OK")
    ))
}

pub fn file_ls(serial_opt: Option<&str>, remote_dir: &str) -> Result<String, String> {
    validate_no_option_injection(remote_dir, "remote_dir")?;
    let serial = resolve_serial(serial_opt)?;
    let quoted = shell_single_quote(remote_dir);
    run_adb_timeout(
        &["-s", &serial, "shell", &format!("ls -la -- {}", quoted)],
        6000,
    )
}

pub fn file_rm(serial_opt: Option<&str>, remote_path: &str) -> Result<String, String> {
    validate_safe_rm_path(remote_path)?;
    let serial = resolve_serial(serial_opt)?;
    let quoted = shell_single_quote(remote_path);
    let _ = run_adb_timeout(
        &["-s", &serial, "shell", &format!("rm -rf -- {}", quoted)],
        6000,
    )?;
    Ok(format!("Removed {}", remote_path))
}

pub fn get_device_wifi_ip(serial: &str) -> Result<String, String> {
    validate_serial(serial)?;
    let out = run_adb_timeout(&["-s", serial, "shell", "ip -4 addr show wlan0"], 4000)
        .unwrap_or_default();
    for line in out.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("inet ")
            && let Some(ip) = rest.split('/').next()
            && !ip.trim().is_empty()
        {
            return Ok(ip.trim().to_string());
        }
    }
    let route = run_adb_timeout(&["-s", serial, "shell", "ip route"], 4000)?;
    for line in route.lines() {
        if line.contains("wlan0") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if let Some(pos) = parts.iter().position(|&w| w == "src")
                && let Some(ip) = parts.get(pos + 1)
            {
                return Ok((*ip).to_string());
            }
        }
    }
    Err(
        "Could not detect active Wi-Fi IPv4 address on wlan0 (ensure phone Wi-Fi is connected)"
            .into(),
    )
}

fn check_adb_wifi_output(op: &str, out: &str) -> Result<(), String> {
    let lower = out.to_ascii_lowercase();
    if lower.contains("failed")
        || lower.contains("unable to")
        || lower.contains("cannot connect")
        || lower.contains("cannot resolve")
        || lower.contains("refused")
        || lower.starts_with("error:")
    {
        return Err(format!("adb {} failed: {}", op, out));
    }
    Ok(())
}

fn wait_for_target_online(target: &str, attempts: usize, delay_ms: u64) -> Result<(), String> {
    for _ in 0..attempts {
        if let Ok(online) = list_online_serials()
            && online.iter().any(|s| s == target)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(delay_ms));
    }
    Err(format!(
        "Wi-Fi ADB target {} did not come online in `adb devices` after connecting. Check phone screen/firewall and retry.",
        target
    ))
}

pub fn wifi_enable_and_connect(serial_opt: Option<&str>, port: u16) -> Result<String, String> {
    if port == 0 {
        return Err("Wi-Fi ADB port must be between 1 and 65535".into());
    }
    let serial = resolve_serial(serial_opt)?;
    ensure_usb_serial_for_wifi_enable(&serial)?;
    let ip = get_device_wifi_ip(&serial)?;
    let port_str = port.to_string();
    let _ = run_adb_timeout(&["-s", &serial, "tcpip", &port_str], 6000)?;
    thread::sleep(Duration::from_millis(800));
    let target = format!("{}:{}", ip, port);
    let conn = run_adb_timeout(&["connect", &target], 8000)?;
    check_adb_wifi_output("connect", &conn)?;
    wait_for_target_online(&target, 6, 350)?;
    Ok(format!(
        "Wi-Fi ADB ready & online at {} -> {}",
        target, conn
    ))
}

pub fn wifi_pair(host_port: &str, code: &str) -> Result<String, String> {
    let clean_hp = validate_wifi_endpoint(host_port)?;
    let clean_code = validate_wifi_pairing_code(code)?;
    let out = run_adb_timeout(&["pair", &clean_hp, &clean_code], 12_000)?;
    check_adb_wifi_output("pair", &out)?;
    Ok(out)
}

pub fn wifi_connect(host_port: &str) -> Result<String, String> {
    let clean_hp = validate_wifi_endpoint(host_port)?;
    let out = run_adb_timeout(&["connect", &clean_hp], 8000)?;
    check_adb_wifi_output("connect", &out)?;
    wait_for_target_online(&clean_hp, 5, 300)?;
    Ok(out)
}

/// Strictly disconnects a single wireless ADB target (`host:port`, `[ipv6]:port`, or mDNS wireless serial).
/// Refuses empty or non-wireless USB serials so accidental calls can never drop every wireless device.
pub fn wifi_disconnect_target(target: &str) -> Result<String, String> {
    let clean_target = validate_wifi_disconnect_target(target)?;
    let out = run_adb_timeout(&["disconnect", &clean_target], 5000)?;
    check_adb_wifi_output("disconnect", &out)?;
    Ok(out)
}

/// Explicitly disconnects ALL wireless ADB targets (`adb disconnect`).
pub fn wifi_disconnect_all() -> Result<String, String> {
    let out = run_adb_timeout(&["disconnect"], 5000)?;
    check_adb_wifi_output("disconnect", &out)?;
    Ok(out)
}

/// Backward-compatible wrapper: disconnects a specific wireless endpoint when `Some(target)` is given,
/// or explicitly disconnects all wireless devices only when `None` is passed.
/// Empty/whitespace-only `Some("")` is rejected rather than silently dropping all wireless devices.
#[allow(dead_code)]
pub fn wifi_disconnect(host_port: Option<&str>) -> Result<String, String> {
    match host_port {
        Some(hp) => wifi_disconnect_target(hp),
        None => wifi_disconnect_all(),
    }
}

pub fn sys_statusbar(serial_opt: Option<&str>, action: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let sub = match action {
        "notifications" | "expand" => "expand-notifications",
        "quick-settings" | "settings" => "expand-settings",
        _ => "collapse",
    };
    let _ = run_adb_timeout(
        &["-s", &serial, "shell", &format!("cmd statusbar {}", sub)],
        4000,
    )?;
    Ok(format!("Statusbar: {}", sub))
}

pub fn sys_logcat(
    serial_opt: Option<&str>,
    lines: usize,
    crash_only: bool,
    pkg_filter: Option<&str>,
) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let n = lines.clamp(1, 500);
    let mut cmd = if crash_only {
        format!("logcat -b crash -d -t {}", n)
    } else {
        format!("logcat -d -t {}", n)
    };
    if let Some(pkg) = pkg_filter.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        validate_android_package(pkg)?;
        let pid_out = run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                &format!("pidof {} 2>/dev/null || true", shell_single_quote(pkg)),
            ],
            3000,
        )
        .unwrap_or_default();
        if let Some(first_pid) = pid_out.split_whitespace().next()
            && first_pid.chars().all(|c| c.is_ascii_digit())
        {
            cmd.push_str(&format!(" --pid={}", first_pid));
        }
    }
    run_adb_timeout(&["-s", &serial, "shell", &cmd], 8000)
}

pub fn sys_prop(serial_opt: Option<&str>, key: Option<&str>) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    match key.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(k) => run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                &format!("getprop {}", shell_single_quote(k)),
            ],
            4000,
        ),
        None => run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                "getprop | grep -E 'ro.product.model|ro.build.version.release|ro.build.version.sdk|ro.build.display.id|sys.boot_completed' || true",
            ],
            5000,
        ),
    }
}

pub fn sys_shell(serial_opt: Option<&str>, shell_cmd: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    run_adb_timeout(&["-s", &serial, "shell", shell_cmd], 15_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_android_package_valid_and_invalid() {
        assert!(validate_android_package("com.android.chrome").is_ok());
        assert!(validate_android_package("dev.droiddom.agent_v2").is_ok());
        assert!(validate_android_package("a.b").is_ok());

        assert!(validate_android_package("").is_err());
        assert!(validate_android_package("chrome").is_err());
        assert!(validate_android_package(".com.example").is_err());
        assert!(validate_android_package("com.example.").is_err());
        assert!(validate_android_package("com..example").is_err());
        assert!(validate_android_package("com.example;reboot").is_err());
        assert!(validate_android_package("com.example'$(id)").is_err());
        assert!(validate_android_package("com.example app").is_err());
        assert!(validate_android_package("-k com.example").is_err());
    }

    #[test]
    fn test_validate_safe_rm_path_guards() {
        assert!(validate_safe_rm_path("/sdcard/Download/report.pdf").is_ok());
        assert!(validate_safe_rm_path("/storage/emulated/0/Pictures/shot_1.png").is_ok());
        assert!(validate_safe_rm_path("/data/local/tmp/droiddom_test.txt").is_ok());

        // Critical root/system/storage paths
        for dangerous in [
            "/",
            "///",
            "/sdcard",
            "/sdcard/",
            "/storage",
            "/storage/",
            "/storage/emulated/0",
            "/storage/emulated/0/",
            "/data",
            "/data/local/tmp",
            "/system",
            "/system/bin/sh",
            "/vendor",
            "/vendor/etc/foo",
            "relative/path",
            "/sdcard/../data/file",
            "/sdcard/Download/a;rm -rf /",
            "/sdcard/Download/a'b",
            "/sdcard/Download/\"bad\"",
            "/sdcard/Download/*",
            "/sdcard/Download/$(id)",
            " /sdcard/Download/x",
        ] {
            assert!(
                validate_safe_rm_path(dangerous).is_err(),
                "expected '{}' to be rejected",
                dangerous
            );
        }
    }

    #[test]
    fn test_option_injection_and_wifi_guards() {
        assert!(validate_no_option_injection("/sdcard/a.txt", "path").is_ok());
        assert!(validate_no_option_injection("./-weird.apk", "path").is_ok());
        assert!(validate_no_option_injection("--sync", "path").is_err());
        assert!(validate_no_option_injection("-a", "path").is_err());

        assert!(validate_wifi_endpoint("192.168.1.5:5555").is_ok());
        assert!(validate_wifi_endpoint("-s").is_err());
        assert!(validate_wifi_endpoint("192.168.1.5").is_err());
        assert!(validate_wifi_endpoint("192.168.1.5:5555;id").is_err());
    }

    #[test]
    fn test_base64_roundtrip_and_png_header() {
        let sample = "你好 DroidDOM 123!@#".as_bytes();
        let enc = base64_encode(sample);
        let dec = base64_decode(&enc).unwrap();
        assert_eq!(dec, sample);

        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&2400u32.to_be_bytes());
        fake_png.extend_from_slice(&1080u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&fake_png), Some((2400, 1080)));
    }

    #[test]
    fn test_read_pipe_bounded_drains_large_input() {
        let data = vec![b'x'; 20_000];
        let captured = read_pipe_bounded(data.as_slice(), 4096);
        assert_eq!(captured.len(), 4096);
    }

    #[test]
    fn test_handoff_notification_body_includes_resume_guidance() {
        let body = format_handoff_notification_body("Complete CAPTCHA verification");
        assert!(body.contains("Complete CAPTCHA verification"));
        assert!(body.contains("droiddom resume"));
        assert!(body.contains("Resume"));

        let empty_body = format_handoff_notification_body("   \n\t ");
        assert!(empty_body.contains("Agent needs your input"));
        assert!(empty_body.contains("droiddom resume"));

        let already = format_handoff_notification_body("Done? Run droiddom resume");
        assert_eq!(already.matches("droiddom resume").count(), 1);
    }

    #[test]
    fn test_apply_no_window_configures_command() {
        let mut cmd = Command::new("adb");
        apply_no_window(&mut cmd);
        assert_eq!(cmd.get_program(), "adb");
    }

    #[test]
    fn test_wifi_endpoint_strict_validation() {
        assert_eq!(
            validate_wifi_endpoint("192.168.1.5:5555").unwrap(),
            "192.168.1.5:5555"
        );
        assert_eq!(
            validate_wifi_endpoint(" 10.0.0.42:37245 ").unwrap(),
            "10.0.0.42:37245"
        );
        assert_eq!(
            validate_wifi_endpoint("pixel-8.local:5555").unwrap(),
            "pixel-8.local:5555"
        );
        assert_eq!(
            validate_wifi_endpoint("localhost:5555").unwrap(),
            "localhost:5555"
        );
        assert_eq!(validate_wifi_endpoint("[::1]:5555").unwrap(), "[::1]:5555");
        assert_eq!(
            validate_wifi_endpoint("[fe80::1]:5555").unwrap(),
            "[fe80::1]:5555"
        );
        assert_eq!(
            validate_wifi_endpoint("[2001:db8::dead:beef]:65535").unwrap(),
            "[2001:db8::dead:beef]:65535"
        );

        for invalid in [
            "",
            "   ",
            "-s",
            "-192.168.1.5:5555",
            "192.168.1.5",
            ":5555",
            "192.168.1.5:",
            "192.168.1.5:0",
            "192.168.1.5:65536",
            "192.168.1.5:99999",
            "192.168.1.5:+5555",
            "192.168.1.5:abc",
            "192.168.1.5:5555;id",
            "192.168.1.5 :5555",
            "192.168.1.5: 5555",
            "999.999.999.999:5555",
            "192.168.1:5555",
            "bad..host:5555",
            ".bad.host:5555",
            "bad-.host:5555",
            "fe80::1:5555",
            "[::1]",
            "[::1]:0",
            "[::1]:65536",
            "[notipv6]:5555",
            "[]:5555",
            "foo[1]:5555",
        ] {
            assert!(
                validate_wifi_endpoint(invalid).is_err(),
                "expected endpoint '{}' to be rejected",
                invalid
            );
        }
    }

    #[test]
    fn test_wifi_pairing_code_validation() {
        assert_eq!(validate_wifi_pairing_code("482910").unwrap(), "482910");
        assert_eq!(validate_wifi_pairing_code(" 001234 ").unwrap(), "001234");

        for invalid in [
            "",
            "12345",
            "1234567",
            "12345a",
            "abcdef",
            "-12345",
            "123 456",
            "123456;id",
        ] {
            assert!(
                validate_wifi_pairing_code(invalid).is_err(),
                "expected pairing code '{}' to be rejected",
                invalid
            );
        }
        // `wifi_pair` must fail validation immediately before spawning adb.
        assert!(wifi_pair("192.168.1.5:37000", "12345").is_err());
        assert!(wifi_pair("192.168.1.5:0", "123456").is_err());
    }

    #[test]
    fn test_wifi_disconnect_target_and_already_wireless_guards() {
        assert!(is_wireless_serial("192.168.1.5:5555"));
        assert!(is_wireless_serial("[fe80::1]:5555"));
        assert!(is_wireless_serial("adb-R5CR123-abc._adb-tls-connect._tcp"));
        assert!(!is_wireless_serial("R5CR123456A"));
        assert!(!is_wireless_serial("emulator-5554"));

        assert_eq!(
            validate_wifi_disconnect_target("192.168.1.5:5555").unwrap(),
            "192.168.1.5:5555"
        );
        assert_eq!(
            validate_wifi_disconnect_target("[fe80::1]:5555").unwrap(),
            "[fe80::1]:5555"
        );
        assert_eq!(
            validate_wifi_disconnect_target("adb-R5CR123-abc._adb-tls-connect._tcp").unwrap(),
            "adb-R5CR123-abc._adb-tls-connect._tcp"
        );

        for invalid in [
            "",
            "   ",
            "R5CR123456A",
            "emulator-5554",
            "-s",
            "192.168.1.5",
            "192.168.1.5:0",
            "192.168.1.5:65536",
            "bad serial._tcp",
        ] {
            assert!(
                wifi_disconnect_target(invalid).is_err(),
                "expected wifi_disconnect_target('{}') to be rejected",
                invalid
            );
        }
        // Empty Some("") must NEVER silently disconnect all wireless devices.
        assert!(wifi_disconnect(Some("")).is_err());
        assert!(wifi_disconnect(Some("   ")).is_err());
        assert!(wifi_disconnect(Some("R5CR123456A")).is_err());

        // Already-wireless serials must be rejected immediately by `wifi_enable_and_connect`.
        for wireless in [
            "192.168.1.5:5555",
            "[fe80::1]:5555",
            "adb-R5CR123-abc._adb-tls-connect._tcp",
        ] {
            let err = wifi_enable_and_connect(Some(wireless), 5555).unwrap_err();
            assert!(
                err.contains("already connected over wireless ADB"),
                "unexpected err for '{}': {}",
                wireless,
                err
            );
        }
        assert!(ensure_usb_serial_for_wifi_enable("R5CR123456A").is_ok());
    }
}
