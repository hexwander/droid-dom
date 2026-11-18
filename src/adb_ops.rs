use crate::adb::{DaemonClient, PrivilegeMode, resolve_serial};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const B64_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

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

pub struct ScreenshotResult {
    pub path: PathBuf,
    pub mime: String,
    pub base64_data: String,
    pub width: i64,
    pub height: i64,
    pub orig_width: i64,
    pub orig_height: i64,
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

    if let Ok(resp) = client.request(&cmd)
        && let Ok(val) = serde_json::from_str::<Value>(&resp)
        && val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)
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
        let target_path = out_path
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| env::temp_dir().join(format!("droiddom_shot_{}.{}", serial, ext)));
        if let Some(parent) = target_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&target_path, &raw_bytes).map_err(|e| e.to_string())?;
        return Ok(ScreenshotResult {
            path: target_path,
            mime,
            base64_data: b64,
            width: val.get("w").and_then(|v| v.as_i64()).unwrap_or(0),
            height: val.get("h").and_then(|v| v.as_i64()).unwrap_or(0),
            orig_width: val.get("origW").and_then(|v| v.as_i64()).unwrap_or(0),
            orig_height: val.get("origH").and_then(|v| v.as_i64()).unwrap_or(0),
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    // Fallback: `adb exec-out screencap -p`
    let out = Command::new("adb")
        .args(["-s", &serial, "exec-out", "screencap", "-p"])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() || out.stdout.len() < 64 {
        return Err(
            "Both UiAutomation.takeScreenshot and screencap failed (check FLAG_SECURE)".into(),
        );
    }
    let target_path = out_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| env::temp_dir().join(format!("droiddom_shot_{}.png", serial)));
    if let Some(parent) = target_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&target_path, &out.stdout).map_err(|e| e.to_string())?;
    let b64 = base64_encode(&out.stdout);
    Ok(ScreenshotResult {
        path: target_path,
        mime: "image/png".into(),
        base64_data: b64,
        width: 0,
        height: 0,
        orig_width: 0,
        orig_height: 0,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

pub fn clipboard_get(serial_opt: Option<&str>, privilege: PrivilegeMode) -> Result<String, String> {
    let client = DaemonClient::connect_or_spawn(serial_opt, privilege)?;
    // On Android 10-17, ClipboardService grants background clipboard read specifically to `com.android.shell` (uid=2000)!
    run_adb_timeout(
        &[
            "-s",
            &client.serial,
            "shell",
            "CLASSPATH=/data/local/tmp/droiddom-agent.jar app_process / dev.droiddom.agent.Main --clip-get",
        ],
        5000,
    )
}

pub fn clipboard_set(
    serial_opt: Option<&str>,
    privilege: PrivilegeMode,
    text: &str,
) -> Result<String, String> {
    let client = DaemonClient::connect_or_spawn(serial_opt, privilege)?;
    let b64 = base64_encode(text.as_bytes());
    let _ = run_adb_timeout(
        &[
            "-s",
            &client.serial,
            "shell",
            &format!(
                "CLASSPATH=/data/local/tmp/droiddom-agent.jar app_process / dev.droiddom.agent.Main --clip-set '{}'",
                b64
            ),
        ],
        5000,
    )?;
    Ok(format!(
        "Clipboard updated ({} chars)",
        text.chars().count()
    ))
}

pub fn run_adb_timeout(args: &[&str], timeout_ms: u64) -> Result<String, String> {
    let mut child = Command::new("adb")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed spawning adb: {}", e))?;

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => {
                let out = child.wait_with_output().map_err(|e| e.to_string())?;
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if !status.success() && stdout.is_empty() {
                    return Err(if stderr.is_empty() {
                        format!("adb exited with {}", status)
                    } else {
                        stderr
                    });
                }
                return Ok(if stdout.is_empty() { stderr } else { stdout });
            }
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    return Err(format!("ADB command timed out after {} ms", timeout_ms));
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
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
    let raw = run_adb_timeout(
        &[
            "-s",
            &serial,
            "shell",
            "dumpsys activity activities | grep -E 'topResumedActivity|ResumedActivity|mResumedActivity' | head -n 4",
        ],
        5000,
    )?;
    if !raw.trim().is_empty() {
        return Ok(raw);
    }
    run_adb_timeout(
        &[
            "-s",
            &serial,
            "shell",
            "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'",
        ],
        5000,
    )
}

pub fn app_info(serial_opt: Option<&str>, pkg: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let clean = pkg.replace('\'', "");
    run_adb_timeout(
        &[
            "-s",
            &serial,
            "shell",
            &format!(
                "dumpsys package '{}' | grep -E 'versionName=|versionCode=|codePath=|userId=|targetSdk=|firstInstallTime=|lastUpdateTime=' | head -n 16",
                clean
            ),
        ],
        6000,
    )
}

pub fn app_stop(serial_opt: Option<&str>, pkg: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let clean = pkg.replace('\'', "");
    let _ = run_adb_timeout(
        &[
            "-s",
            &serial,
            "shell",
            &format!("am force-stop '{}'", clean),
        ],
        5000,
    )?;
    Ok(format!("Force-stopped {}", clean))
}

pub fn app_clear(serial_opt: Option<&str>, pkg: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let clean = pkg.replace('\'', "");
    let out = run_adb_timeout(
        &["-s", &serial, "shell", &format!("pm clear '{}'", clean)],
        8000,
    )?;
    Ok(format!("Cleared {}: {}", clean, out))
}

pub fn app_install(serial_opt: Option<&str>, apk_path: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    run_adb_timeout(&["-s", &serial, "install", "-r", "-g", apk_path], 60_000)
}

pub fn app_uninstall(
    serial_opt: Option<&str>,
    pkg: &str,
    keep_data: bool,
) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    if keep_data {
        run_adb_timeout(
            &["-s", &serial, "shell", "pm", "uninstall", "-k", pkg],
            15_000,
        )
    } else {
        run_adb_timeout(&["-s", &serial, "uninstall", pkg], 15_000)
    }
}

pub fn file_push(
    serial_opt: Option<&str>,
    local_path: &str,
    remote_opt: Option<&str>,
) -> Result<String, String> {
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

    let out = run_adb_timeout(&["-s", &serial, "push", local_path, &remote_dest], 45_000)?;

    // Auto-trigger Android MediaScanner broadcast for media files so Gallery / Xianyu / Xiaohongshu / WeChat see them!
    let lower = remote_dest.to_ascii_lowercase();
    let is_media = [
        ".png", ".jpg", ".jpeg", ".webp", ".gif", ".mp4", ".mov", ".mp3",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext));
    if is_media {
        let escaped = remote_dest.replace('\'', "'\\''");
        let _ = run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                &format!(
                    "am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d 'file://{}' >/dev/null 2>&1 || true",
                    escaped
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
    let serial = resolve_serial(serial_opt)?;
    let local_dest = local_opt.unwrap_or(".");
    let out = run_adb_timeout(&["-s", &serial, "pull", remote_path, local_dest], 45_000)?;
    Ok(format!(
        "Pulled {} -> {} ({})",
        remote_path,
        local_dest,
        out.lines().last().unwrap_or("OK")
    ))
}

pub fn file_ls(serial_opt: Option<&str>, remote_dir: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let escaped = remote_dir.replace('\'', "'\\''");
    run_adb_timeout(
        &["-s", &serial, "shell", &format!("ls -la '{}'", escaped)],
        6000,
    )
}

pub fn file_rm(serial_opt: Option<&str>, remote_path: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let escaped = remote_path.replace('\'', "'\\''");
    let _ = run_adb_timeout(
        &["-s", &serial, "shell", &format!("rm -rf '{}'", escaped)],
        6000,
    )?;
    Ok(format!("Removed {}", remote_path))
}

pub fn get_device_wifi_ip(serial: &str) -> Result<String, String> {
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

pub fn wifi_enable_and_connect(serial_opt: Option<&str>, port: u16) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let ip = get_device_wifi_ip(&serial)?;
    let port_str = port.to_string();
    let _ = run_adb_timeout(&["-s", &serial, "tcpip", &port_str], 6000)?;
    thread::sleep(Duration::from_millis(900));
    let target = format!("{}:{}", ip, port);
    let conn = run_adb_timeout(&["connect", &target], 6000)?;
    Ok(format!("Wi-Fi ADB ready at {} -> {}", target, conn))
}

pub fn wifi_pair(host_port: &str, code: &str) -> Result<String, String> {
    run_adb_timeout(&["pair", host_port, code], 12_000)
}

pub fn wifi_connect(host_port: &str) -> Result<String, String> {
    run_adb_timeout(&["connect", host_port], 8000)
}

pub fn wifi_disconnect(host_port: Option<&str>) -> Result<String, String> {
    match host_port {
        Some(hp) if !hp.trim().is_empty() => run_adb_timeout(&["disconnect", hp], 5000),
        _ => run_adb_timeout(&["disconnect"], 5000),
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
        let pid_out = run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                &format!("pidof '{}' 2>/dev/null || true", pkg.replace('\'', "")),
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
                &format!("getprop '{}'", k.replace('\'', "")),
            ],
            4000,
        ),
        None => run_adb_timeout(
            &[
                "-s",
                &serial,
                "shell",
                "getprop | grep -E 'ro.product.model|ro.build.version.release|ro.build.version.sdk|ro.build.display.id|sys.boot_completed'",
            ],
            5000,
        ),
    }
}

pub fn sys_shell(serial_opt: Option<&str>, shell_cmd: &str) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    run_adb_timeout(&["-s", &serial, "shell", shell_cmd], 15_000)
}
