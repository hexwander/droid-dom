use crate::adb_ops::{
    apply_no_window, is_wireless_serial, resolve_adb_binary, run_adb_os_timeout,
    run_adb_raw_timeout, run_adb_timeout,
};
use serde_json::Value;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub static EMBEDDED_AGENT_JAR: &[u8] = include_bytes!("../agent/build/droiddom-agent.jar");
const REMOTE_JAR_PATH: &str = "/data/local/tmp/droiddom-agent.jar";
const REMOTE_FP_PATH: &str = "/data/local/tmp/droiddom-agent.fp";
const DEVICE_TCP_TARGET: &str = "tcp:27918";
const DEVICE_VIDEO_TCP_TARGET: &str = "tcp:27919";

const DEFAULT_SOCKET_READ_TIMEOUT_MS: u64 = 8000;
const SPAWN_LOCK_WAIT_MS: u64 = 25_000;
const WIRELESS_DEVICE_META_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedDeviceMeta {
    transport_id: String,
    model: String,
    product: String,
    android_version: String,
    hw_serial: String,
    cached_at: Instant,
}

static AGENT_FINGERPRINT_CACHE: OnceLock<String> = OnceLock::new();
static ROOT_FLAVOR_CACHE: OnceLock<Mutex<HashMap<String, RootFlavor>>> = OnceLock::new();
static DEVICE_META_CACHE: OnceLock<Mutex<HashMap<String, CachedDeviceMeta>>> = OnceLock::new();
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PrivilegeMode {
    Auto,
    Root,
    Shell,
}

/// Discovered execution flavor across rooted (Magisk / KernelSU / APatch / adb root) & unrooted ROMs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RootFlavor {
    /// `adbd` itself is already running as uid=0 (`adb root` on AOSP userdebug / LineageOS)
    DirectAdbRoot,
    /// Magisk / KernelSU / KernelSU-Next / APatch (`su -c '<cmd>'`)
    SuDashC,
    /// AOSP / Toybox su (`su 0 sh -c '<cmd>'`)
    SuZeroSh,
    /// Unrooted standard ADB shell (`uid=2000`)
    UnrootedShell,
}

impl RootFlavor {
    pub fn label(&self) -> &'static str {
        match self {
            RootFlavor::DirectAdbRoot => "adb-root (uid=0)",
            RootFlavor::SuDashC => "su -c (Magisk/KSU/APatch uid=0)",
            RootFlavor::SuZeroSh => "su 0 sh -c (Toybox uid=0)",
            RootFlavor::UnrootedShell => "shell (uid=2000)",
        }
    }

    pub fn is_root(&self) -> bool {
        !matches!(self, RootFlavor::UnrootedShell)
    }

    pub fn wrap_shell_cmd(&self, inner_cmd: &str) -> String {
        let escaped = inner_cmd.replace('\'', "'\\''");
        match self {
            RootFlavor::DirectAdbRoot | RootFlavor::UnrootedShell => inner_cmd.to_string(),
            RootFlavor::SuDashC => format!("su -c '{}'", escaped),
            RootFlavor::SuZeroSh => format!("su 0 sh -c '{}'", escaped),
        }
    }
}

/// Validates an ADB serial (`^[A-Za-z0-9._:\-]{1,64}$` or bracketed IPv6 `[<ipv6>]:<port>`,
/// disallowing leading `-`, whitespace, or shell metacharacters).
pub fn validate_serial(serial: &str) -> Result<(), String> {
    if serial.is_empty() || serial.len() > 64 {
        return Err(format!(
            "Invalid ADB serial '{}': must be 1..=64 characters",
            serial
        ));
    }
    if serial.starts_with('-') {
        return Err(format!(
            "Invalid ADB serial '{}': leading '-' is disallowed",
            serial
        ));
    }
    if let Some(rest) = serial.strip_prefix('[') {
        let Some((addr, port_str)) = rest.split_once("]:") else {
            return Err(format!(
                "Invalid bracketed IPv6 ADB serial '{}': expected [<ipv6>]:<port>",
                serial
            ));
        };
        if addr.is_empty()
            || !addr.contains(':')
            || !addr
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return Err(format!(
                "Invalid bracketed IPv6 address in ADB serial '{}'",
                serial
            ));
        }
        port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("Invalid port in IPv6 ADB serial '{}'", serial))?;
        return Ok(());
    }
    if !serial
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(format!(
            "Invalid ADB serial '{}': only [A-Za-z0-9._:-] (or bracketed [<ipv6>]:<port>) characters are allowed",
            serial
        ));
    }
    Ok(())
}

/// Replaces any character outside `[A-Za-z0-9._-]` (such as `:` in Wi-Fi serials) with `_` for safe filenames.
pub fn sanitize_serial_for_filename(serial: &str) -> String {
    let trimmed = serial.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    let mut safe: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while safe.contains("..") {
        safe = safe.replace("..", "__");
    }
    if safe == "." || safe.is_empty() {
        "unknown".to_string()
    } else {
        safe
    }
}

/// Computes the full 256-bit (64 lowercase hex characters) SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let pad_len = (64 - ((data.len() + 9) % 64)) % 64;
    let mut padded = Vec::with_capacity(data.len() + 1 + pad_len + 8);
    padded.extend_from_slice(data);
    padded.push(0x80);
    padded.resize(padded.len() + pad_len, 0);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, &chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (&ki, &wi) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    format!(
        "{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7]
    )
}

fn sha256_prefix16_hex(data: &[u8]) -> String {
    sha256_hex(data)[..32].to_string()
}

/// Returns a deterministic 128-bit hex fingerprint of `EMBEDDED_AGENT_JAR`, computed once.
pub fn agent_jar_fingerprint() -> &'static str {
    AGENT_FINGERPRINT_CACHE
        .get_or_init(|| sha256_prefix16_hex(EMBEDDED_AGENT_JAR))
        .as_str()
}

fn clean_env_var(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| {
            let trimmed = v.trim();
            trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .map(str::trim)
                .unwrap_or(trimmed)
                .to_string()
        })
        .filter(|v| !v.is_empty())
}

fn private_state_dir_from(
    is_windows: bool,
    local_app_data: Option<&str>,
    user_profile: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    home: Option<&str>,
    uid_tag: u32,
) -> PathBuf {
    if is_windows {
        if let Some(lad) = local_app_data {
            return PathBuf::from(lad).join("droiddom").join("state");
        }
        if let Some(up) = user_profile {
            return PathBuf::from(up)
                .join("AppData")
                .join("Local")
                .join("droiddom")
                .join("state");
        }
        return env::temp_dir().join(format!("droiddom-state-{}", uid_tag));
    }
    if let Some(xdg) = xdg_runtime_dir {
        return PathBuf::from(xdg).join("droiddom");
    }
    if let Some(h) = home {
        return PathBuf::from(h).join(".droiddom").join("state");
    }
    env::temp_dir().join(format!("droiddom-state-{}", uid_tag))
}

fn ensure_private_dir_perms(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
}

/// Returns a per-user private directory for sensitive runtime state (daemon tokens,
/// fast-path connection caches, lockfiles, and compiled DOM ref caches).
/// - Windows: `%LOCALAPPDATA%\droiddom\state`
/// - Unix/macOS: `$XDG_RUNTIME_DIR/droiddom` or `~/.droiddom/state` (`0o700` permissions).
pub fn private_state_dir() -> PathBuf {
    #[cfg(unix)]
    let uid_tag = {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() }
    };
    #[cfg(not(unix))]
    let uid_tag = std::process::id();

    let lad = clean_env_var("LOCALAPPDATA");
    let up = clean_env_var("USERPROFILE");
    let xdg = clean_env_var("XDG_RUNTIME_DIR");
    let home = clean_env_var("HOME");
    let dir = private_state_dir_from(
        cfg!(target_os = "windows"),
        lad.as_deref(),
        up.as_deref(),
        xdg.as_deref(),
        home.as_deref(),
        uid_tag,
    );
    ensure_private_dir_perms(&dir);
    dir
}

fn generate_daemon_token() -> String {
    let mut out = String::with_capacity(32);
    for round in 0..2u64 {
        let rs1 = RandomState::new();
        let mut h1 = rs1.build_hasher();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        h1.write_u128(nanos);
        h1.write_u32(std::process::id());
        h1.write_u64(TOKEN_SEQ.fetch_add(1, Ordering::Relaxed));
        h1.write_u64(round);
        let rs2 = RandomState::new();
        let mut h2 = rs2.build_hasher();
        h2.write_u64(h1.finish());
        out.push_str(&format!("{:016x}", h2.finish()));
    }
    out
}

fn is_verified_hw_serial(hw: &str) -> bool {
    let trimmed = hw.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("unknown")
        && validate_serial(trimmed).is_ok()
}

fn token_file_path(key: &str) -> PathBuf {
    private_state_dir().join(format!(
        "droiddom_tok_{}.txt",
        sanitize_serial_for_filename(key)
    ))
}

fn legacy_temp_token_file_path(key: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "droiddom_tok_{}.txt",
        sanitize_serial_for_filename(key)
    ))
}

fn read_token_file(key: &str) -> Option<String> {
    let raw = fs::read_to_string(token_file_path(key)).ok()?;
    let tok = raw.trim();
    if tok.is_empty() || !tok.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(tok.to_string())
}

fn daemon_identity_key<'a>(serial: &'a str, hw_serial: Option<&'a str>) -> &'a str {
    hw_serial
        .map(str::trim)
        .filter(|h| is_verified_hw_serial(h))
        .unwrap_or(serial)
}

fn persist_daemon_auth_token_for_device(
    serial: &str,
    hw_serial: Option<&str>,
    token: &str,
) -> Result<(), String> {
    let key = daemon_identity_key(serial, hw_serial);
    let path = token_file_path(key);
    atomic_write_file(&path, token.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    if key != serial {
        // Remove stale per-transport token so the shared hw_serial token is the sole source of truth (`X-BUG-P1-14`).
        let _ = fs::remove_file(token_file_path(serial));
    }
    Ok(())
}

fn cached_hw_serial_local_only(serial: &str) -> Option<String> {
    let trimmed = serial.trim();
    if validate_serial(trimmed).is_err() {
        return None;
    }
    if let Some(cache) = DEVICE_META_CACHE.get()
        && let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(trimmed)
        && (!is_wireless_serial(trimmed)
            || Instant::now().saturating_duration_since(entry.cached_at)
                <= WIRELESS_DEVICE_META_TTL)
        && is_verified_hw_serial(&entry.hw_serial)
    {
        return Some(entry.hw_serial.clone());
    }
    if let Ok(raw) = fs::read_to_string(fastpath_cache_file(trimmed))
        && let Ok(cached) = serde_json::from_str::<FastPathConnEntry>(&raw)
        && cached.serial == trimmed
        && let Some(hw) = cached.device_serialno
        && is_verified_hw_serial(&hw)
    {
        return Some(hw);
    }
    None
}

fn daemon_auth_token_with_hint(serial: &str, hw_serial_hint: Option<&str>) -> Option<String> {
    if let Some(hw) = hw_serial_hint
        .map(str::trim)
        .filter(|h| is_verified_hw_serial(h))
        && let Some(tok) = read_token_file(hw)
    {
        return Some(tok);
    }
    if let Some(hw) = cached_hw_serial_local_only(serial)
        && let Some(tok) = read_token_file(&hw)
    {
        return Some(tok);
    }
    read_token_file(serial)
}

/// Returns the persisted daemon authentication token for `serial`, resolving shared physical
/// `hw_serial` tokens first when cached/known so USB & Wi-Fi aliases share one running micro-agent
/// without mutual `pkill` (`X-BUG-P1-14`). Pure local lookup (zero ADB spawns).
pub fn daemon_auth_token(serial: &str) -> Option<String> {
    daemon_auth_token_with_hint(serial, None)
}

/// Writes `bytes` to a sibling temp file and atomically renames it over `path`.
/// Files written under `private_state_dir()` are created with `0o600` permissions on Unix.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let priv_dir = private_state_dir();
    let is_private = path.starts_with(&priv_dir);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating directory '{}': {}", parent.display(), e))?;
        if is_private {
            ensure_private_dir_perms(parent);
        }
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("droiddom_tmp");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{}.tmp.{}.{}", base_name, std::process::id(), seq));

    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if is_private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp_path)
            .map_err(|e| format!("Failed creating temp file '{}': {}", tmp_path.display(), e))?;
        if let Err(e) = f.write_all(bytes) {
            drop(f);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "Failed writing temp file '{}': {}",
                tmp_path.display(),
                e
            ));
        }
        let _ = f.flush();
    }

    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => {
                #[cfg(unix)]
                if is_private {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
                }
                return Ok(());
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(format!(
        "Failed atomically replacing '{}': {}",
        path.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    ))
}

/// Validates a JSON response returned by the Android agent and turns `ok: false` into an explicit error.
pub fn check_agent_ok(resp_json: &str) -> Result<Value, String> {
    let trimmed = resp_json.trim();
    let val: Value = serde_json::from_str(trimmed).map_err(|e| {
        let preview: String = trimmed.chars().take(160).collect();
        format!("Invalid agent JSON response: {} | raw={}", e, preview)
    })?;

    match val.get("ok").and_then(|v| v.as_bool()) {
        Some(true) => Ok(val),
        Some(false) => {
            let err_code = val
                .get("err")
                .or_else(|| val.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let msg = val.get("message").and_then(|v| v.as_str()).unwrap_or("");

            if err_code == "STALE_REF" {
                let expected = val
                    .get("expectedEpoch")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".into());
                let got = val
                    .get("gotEpoch")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".into());
                return Err(format!(
                    "STALE_REF: snapshot epoch mismatch (expected={}, got={}). Take a fresh snapshot before acting on @refs.",
                    expected, got
                ));
            }

            if !err_code.is_empty() && !msg.is_empty() && err_code != msg {
                Err(format!("{}: {}", err_code, msg))
            } else if !err_code.is_empty() {
                Err(err_code.to_string())
            } else if !msg.is_empty() {
                Err(msg.to_string())
            } else {
                Err(format!("Agent operation failed: {}", trimmed))
            }
        }
        None => {
            let preview: String = trimmed.chars().take(160).collect();
            Err(format!("Agent response missing 'ok' field: {}", preview))
        }
    }
}

pub struct DaemonClient {
    pub serial: String,
    pub port: u16,
    pub flavor: RootFlavor,
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    invalidated: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct FastPathConnEntry {
    serial: String,
    port: u16,
    flavor: RootFlavor,
    mode_tag: u8,
    #[serde(default)]
    jar_len: usize,
    #[serde(default)]
    jar_fp: String,
    #[serde(default)]
    device_serialno: Option<String>,
    #[serde(default)]
    agent_version: Option<String>,
    #[serde(default)]
    daemon_uid: Option<u32>,
}

fn mode_to_tag(mode: PrivilegeMode) -> u8 {
    match mode {
        PrivilegeMode::Auto => 0,
        PrivilegeMode::Root => 1,
        PrivilegeMode::Shell => 2,
    }
}

fn fastpath_cache_file(serial: &str) -> PathBuf {
    private_state_dir().join(format!(
        "droiddom_fastconn_{}.json",
        sanitize_serial_for_filename(serial)
    ))
}

fn legacy_temp_fastpath_file(serial: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "droiddom_fastconn_{}.json",
        sanitize_serial_for_filename(serial)
    ))
}

fn legacy_default_fastpath_file() -> PathBuf {
    env::temp_dir().join("droiddom_fastconn_default.json")
}

fn parse_ping_uid(ping_val: &Value) -> Option<u32> {
    ping_val
        .get("uid")
        .and_then(|v| v.as_u64())
        .and_then(|u| u32::try_from(u).ok())
}

fn verify_ping_privilege(
    ping_val: &Value,
    mode: PrivilegeMode,
    expected_flavor: RootFlavor,
) -> Result<Option<u32>, String> {
    let uid = parse_ping_uid(ping_val);
    match mode {
        PrivilegeMode::Root => match uid {
            Some(0) => Ok(Some(0)),
            Some(u) => Err(format!(
                "Daemon privilege mismatch: requested Root (uid=0), but running daemon reported uid={}",
                u
            )),
            None => Err(
                "Daemon ping response missing 'uid' field; cannot verify Root (uid=0) privilege"
                    .into(),
            ),
        },
        PrivilegeMode::Shell => match uid {
            Some(u) if u != 0 => Ok(Some(u)),
            Some(0) => Err(
                "Daemon privilege mismatch: requested Shell (uid!=0), but running daemon reported uid=0"
                    .into(),
            ),
            _ => Err(
                "Daemon ping response missing 'uid' field; cannot verify Shell (uid!=0) privilege"
                    .into(),
            ),
        },
        PrivilegeMode::Auto => {
            if let Some(u) = uid
                && (u == 0) != expected_flavor.is_root()
            {
                return Err(format!(
                    "Daemon privilege mismatch in Auto mode: expected {}, got uid={}",
                    expected_flavor.label(),
                    u
                ));
            }
            Ok(uid)
        }
    }
}

fn save_fastpath_entry(
    serial: &str,
    port: u16,
    flavor: RootFlavor,
    mode: PrivilegeMode,
    ping_val: &Value,
) {
    let device_serialno = ping_val
        .get("serial")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let agent_version = ping_val
        .get("agentVersion")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let daemon_uid = parse_ping_uid(ping_val);

    let entry = FastPathConnEntry {
        serial: serial.to_string(),
        port,
        flavor,
        mode_tag: mode_to_tag(mode),
        jar_len: EMBEDDED_AGENT_JAR.len(),
        jar_fp: agent_jar_fingerprint().to_string(),
        device_serialno: device_serialno.clone(),
        agent_version,
        daemon_uid,
    };
    if let Some(hw) = device_serialno
        .as_deref()
        .filter(|h| is_verified_hw_serial(h))
    {
        record_probed_hw_serial_in_cache(serial, None, hw);
    }
    if let Ok(json_str) = serde_json::to_string(&entry) {
        let _ = atomic_write_file(&fastpath_cache_file(serial), json_str.as_bytes());
    }
}

fn is_transport_endpoint_serial(serial: &str) -> bool {
    serial.contains(':') || serial.starts_with("emulator-") || serial.contains("._tcp")
}

fn verify_ping_identity(
    serial: &str,
    ping_val: &Value,
    expected_hw_serial: Option<&str>,
    expected_agent_version: Option<&str>,
) -> Result<(), String> {
    if ping_val.get("pong").and_then(|v| v.as_bool()) != Some(true) {
        return Err(format!("Unexpected ping response: {}", ping_val));
    }

    let resp_serial = ping_val
        .get("serial")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let (Some(exp), Some(got)) = (expected_hw_serial.filter(|s| !s.is_empty()), resp_serial) {
        if got != exp {
            return Err(format!(
                "Fast-path ping serial mismatch for {}: expected hw serial '{}', got '{}'",
                serial, exp, got
            ));
        }
    } else if !is_transport_endpoint_serial(serial)
        && let Some(got) = resp_serial
        && got != serial
    {
        return Err(format!(
            "Fast-path ping serial mismatch: expected '{}', got '{}'",
            serial, got
        ));
    }

    if let (Some(exp_ver), Some(got_ver)) = (
        expected_agent_version.filter(|s| !s.is_empty()),
        ping_val
            .get("agentVersion")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) && got_ver != exp_ver
    {
        return Err(format!(
            "Agent version mismatch: expected '{}', got '{}'",
            exp_ver, got_ver
        ));
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsFileLockError {
    Contended(String),
    Io(String),
}

impl fmt::Display for OsFileLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OsFileLockError::Contended(msg) => write!(f, "lock contended: {}", msg),
            OsFileLockError::Io(msg) => write!(f, "lock I/O error: {}", msg),
        }
    }
}

impl std::error::Error for OsFileLockError {}

/// Kernel-enforced non-blocking exclusive file lock held on an open `File` handle.
/// Automatically released by the OS kernel on drop or process crash (zero unlink-reclaim TOCTOU).
pub struct OsFileLock {
    file: File,
    #[allow(dead_code)]
    path: PathBuf,
}

#[cfg(target_os = "windows")]
mod os_lock_impl {
    use super::OsFileLockError;
    use std::ffi::c_void;
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    // Lock a 1-byte sentinel far beyond small diagnostic metadata at byte offset 0 so contending
    // processes can still read holder diagnostics without hitting mandatory-lock read errors.
    const WIN_LOCK_OFFSET_LOW: u32 = 0xFFFF_FFFE;
    const WIN_LOCK_OFFSET_HIGH: u32 = 0;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const ERROR_LOCK_VIOLATION: u32 = 33;
    const ERROR_IO_PENDING: u32 = 997;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LockFileEx(
            h_file: *mut c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            h_file: *mut c_void,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn GetLastError() -> u32;
    }

    fn sentinel_overlapped() -> Overlapped {
        Overlapped {
            internal: 0,
            internal_high: 0,
            offset: WIN_LOCK_OFFSET_LOW,
            offset_high: WIN_LOCK_OFFSET_HIGH,
            h_event: std::ptr::null_mut(),
        }
    }

    pub fn try_lock(file: &File, path: &Path) -> Result<(), OsFileLockError> {
        let mut ov = sentinel_overlapped();
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut ov,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_LOCK_VIOLATION || code == ERROR_IO_PENDING {
            Err(OsFileLockError::Contended(String::new()))
        } else {
            Err(OsFileLockError::Io(format!(
                "LockFileEx failed on '{}' (Win32 error {})",
                path.display(),
                code
            )))
        }
    }

    pub fn unlock(file: &File) {
        let mut ov = sentinel_overlapped();
        unsafe {
            let _ = UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut ov);
        }
    }
}

#[cfg(unix)]
mod os_lock_impl {
    use super::OsFileLockError;
    use std::fs::File;
    use std::io::ErrorKind;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;

    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    pub fn try_lock(file: &File, path: &Path) -> Result<(), OsFileLockError> {
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::WouldBlock {
            Err(OsFileLockError::Contended(String::new()))
        } else {
            Err(OsFileLockError::Io(format!(
                "flock failed on '{}': {}",
                path.display(),
                err
            )))
        }
    }

    pub fn unlock(file: &File) {
        unsafe {
            let _ = flock(file.as_raw_fd(), LOCK_UN);
        }
    }
}

fn read_lock_holder_metadata(file: &mut File) -> String {
    let mut buf = [0u8; 512];
    if file.seek(SeekFrom::Start(0)).is_err() {
        return String::new();
    }
    match file.read(&mut buf) {
        Ok(n) if n > 0 => String::from_utf8_lossy(&buf[..n]).trim().to_string(),
        _ => String::new(),
    }
}

impl OsFileLock {
    /// Attempts a non-blocking exclusive OS file lock on `path` and writes diagnostic `metadata`
    /// while holding the lock. Never unlinks the lock path on contention or drop.
    pub fn try_acquire(path: &Path, metadata: &str) -> Result<Self, OsFileLockError> {
        let priv_dir = private_state_dir();
        let is_private = path.starts_with(&priv_dir);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                OsFileLockError::Io(format!(
                    "Failed creating lock directory '{}': {}",
                    parent.display(),
                    e
                ))
            })?;
            if is_private {
                ensure_private_dir_perms(parent);
            }
        }

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(path).map_err(|e| {
            OsFileLockError::Io(format!(
                "Failed opening lock file '{}': {}",
                path.display(),
                e
            ))
        })?;

        match os_lock_impl::try_lock(&file, path) {
            Ok(()) => {
                let _ = file.set_len(0);
                let _ = file.seek(SeekFrom::Start(0));
                let _ = file.write_all(metadata.as_bytes());
                let _ = file.flush();
                Ok(Self {
                    file,
                    path: path.to_path_buf(),
                })
            }
            Err(OsFileLockError::Contended(_)) => {
                let holder = read_lock_holder_metadata(&mut file);
                Err(OsFileLockError::Contended(holder))
            }
            Err(e) => Err(e),
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for OsFileLock {
    fn drop(&mut self) {
        os_lock_impl::unlock(&self.file);
    }
}

struct SpawnLockGuard {
    _lock: OsFileLock,
}

impl SpawnLockGuard {
    fn acquire(serial: &str) -> Result<Self, String> {
        let lock_path = private_state_dir().join(format!(
            "droiddom_spawn_{}.lock",
            sanitize_serial_for_filename(serial)
        ));
        Self::acquire_at(lock_path, serial, SPAWN_LOCK_WAIT_MS)
    }

    fn acquire_at(lock_path: PathBuf, serial: &str, wait_ms: u64) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let meta = format!("pid={} serial={}\n", std::process::id(), serial);

        loop {
            match OsFileLock::try_acquire(&lock_path, &meta) {
                Ok(lock) => return Ok(Self { _lock: lock }),
                Err(OsFileLockError::Contended(holder)) => {
                    if Instant::now() >= deadline {
                        let suffix = if holder.is_empty() {
                            String::new()
                        } else {
                            format!(" (held by {})", holder)
                        };
                        return Err(format!(
                            "Timed out waiting for daemon spawn lock on {}{}",
                            serial, suffix
                        ));
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(OsFileLockError::Io(e)) => {
                    return Err(format!(
                        "Failed acquiring spawn lock '{}': {}",
                        lock_path.display(),
                        e
                    ));
                }
            }
        }
    }
}

impl DaemonClient {
    pub fn connect_or_spawn(serial_opt: Option<&str>, mode: PrivilegeMode) -> Result<Self, String> {
        // Resolve exact serial first (NEVER reuse a global cross-device default cache!)
        let serial = resolve_serial(serial_opt)?;

        // 0. Per-serial ultra-fast zero-ADB-spawn warm TCP path (<0.5ms connect, verified by token + fingerprint + ping serial + uid!)
        if let Ok(raw) = fs::read_to_string(fastpath_cache_file(&serial))
            && let Ok(cached) = serde_json::from_str::<FastPathConnEntry>(&raw)
            && cached.serial == serial
            && cached.jar_fp == agent_jar_fingerprint()
            && cached.jar_len == EMBEDDED_AGENT_JAR.len()
            && cached.mode_tag == mode_to_tag(mode)
            && cached.daemon_uid.is_none_or(|u| match mode {
                PrivilegeMode::Root => u == 0,
                PrivilegeMode::Shell => u != 0,
                PrivilegeMode::Auto => (u == 0) == cached.flavor.is_root(),
            })
            && let Ok(mut client) = Self::try_dial_with_timeout_and_hint(
                &cached.serial,
                cached.port,
                cached.flavor,
                90,
                cached.device_serialno.as_deref(),
            )
            && let Ok(ping_val) = client.ping_value()
            && verify_ping_identity(
                &serial,
                &ping_val,
                cached.device_serialno.as_deref(),
                cached.agent_version.as_deref(),
            )
            .is_ok()
            && verify_ping_privilege(&ping_val, mode, cached.flavor).is_ok()
        {
            return Ok(client);
        }

        let detected_flavor = probe_root_flavor(&serial);
        let target_flavor = match mode {
            PrivilegeMode::Shell => RootFlavor::UnrootedShell,
            PrivilegeMode::Root => {
                if detected_flavor.is_root() {
                    detected_flavor
                } else {
                    return Err(format!(
                        "Device {} does not expose root (`su` or `adb root`), cannot force --privilege root",
                        serial
                    ));
                }
            }
            PrivilegeMode::Auto => detected_flavor,
        };

        // Resolve physical hardware serial so USB & Wi-Fi aliases of the same phone share one
        // SpawnLockGuard and daemon auth token without mutual `pkill` (`X-BUG-P1-14`).
        let hw_serial = resolve_hw_serial_cached_or_probe(&serial);
        let daemon_key = daemon_identity_key(&serial, hw_serial.as_deref());

        // 1. Reuse warm daemon if already alive AND matches embedded jar fingerprint AND privilege UID
        if remote_jar_matches_embedded(&serial)
            && let Some(existing_port) = find_existing_forward_port(&serial)
            && let Ok(mut client) = Self::try_dial_with_timeout_and_hint(
                &serial,
                existing_port,
                target_flavor,
                400,
                Some(daemon_key),
            )
            && let Ok(ping_val) = client.ping_value()
            && verify_ping_identity(&serial, &ping_val, hw_serial.as_deref(), None).is_ok()
            && verify_ping_privilege(&ping_val, mode, target_flavor).is_ok()
        {
            save_fastpath_entry(&serial, existing_port, target_flavor, mode, &ping_val);
            return Ok(client);
        }

        // 2. Serialize cold push + spawn per physical hw_serial (falling back to transport serial)
        // so concurrent USB/Wi-Fi callers for the same handset never `pkill` each other (`X-BUG-P1-14`).
        let _spawn_lock = SpawnLockGuard::acquire(daemon_key)?;

        // Re-check warm daemon after acquiring spawn lock (another caller or sibling transport may have started it)
        if remote_jar_matches_embedded(&serial) {
            if let Some(existing_port) = find_existing_forward_port(&serial)
                && let Ok(mut client) = Self::try_dial_with_timeout_and_hint(
                    &serial,
                    existing_port,
                    target_flavor,
                    400,
                    Some(daemon_key),
                )
                && let Ok(ping_val) = client.ping_value()
                && verify_ping_identity(&serial, &ping_val, hw_serial.as_deref(), None).is_ok()
                && verify_ping_privilege(&ping_val, mode, target_flavor).is_ok()
            {
                save_fastpath_entry(&serial, existing_port, target_flavor, mode, &ping_val);
                return Ok(client);
            }
            // If another transport (e.g. USB vs Wi-Fi) for the same hw_serial already has a live
            // resident daemon and shared auth token, attach a transport-local forward WITHOUT pkill!
            if daemon_auth_token_with_hint(&serial, Some(daemon_key)).is_some()
                && let Ok(new_port) = setup_adb_forward(&serial)
                && let Ok(mut client) = Self::try_dial_with_timeout_and_hint(
                    &serial,
                    new_port,
                    target_flavor,
                    400,
                    Some(daemon_key),
                )
                && let Ok(ping_val) = client.ping_value()
                && verify_ping_identity(&serial, &ping_val, hw_serial.as_deref(), None).is_ok()
                && verify_ping_privilege(&ping_val, mode, target_flavor).is_ok()
            {
                save_fastpath_entry(&serial, new_port, target_flavor, mode, &ping_val);
                return Ok(client);
            }
        }

        // 3. Push embedded jar + fingerprint marker
        push_embedded_jar(&serial)?;

        // 4. Generate fresh 32-hex auth token, persist keyed by verified hw_serial (fallback: serial),
        // and spawn detached resident daemon
        let auth_token = generate_daemon_token();
        persist_daemon_auth_token_for_device(&serial, hw_serial.as_deref(), &auth_token)?;
        spawn_remote_daemon(&serial, target_flavor, &auth_token)?;

        // 5. Prune stale forwards and bind fresh dynamic host TCP port -> device:27918 (per transport)
        let port = setup_adb_forward(&serial)?;

        // 6. Poll socket readiness up to 3.5s
        let deadline = Instant::now() + Duration::from_millis(3500);
        let mut last_err = String::from("Daemon socket not ready");
        while Instant::now() < deadline {
            match Self::try_dial_with_timeout_and_hint(
                &serial,
                port,
                target_flavor,
                400,
                Some(daemon_key),
            ) {
                Ok(mut client) => match client.ping_value() {
                    Ok(ping_val) => {
                        match verify_ping_identity(&serial, &ping_val, hw_serial.as_deref(), None)
                            .and_then(|()| verify_ping_privilege(&ping_val, mode, target_flavor))
                        {
                            Ok(_) => {
                                save_fastpath_entry(&serial, port, target_flavor, mode, &ping_val);
                                return Ok(client);
                            }
                            Err(e) => last_err = e,
                        }
                    }
                    Err(e) => last_err = e,
                },
                Err(e) => last_err = e,
            }
            thread::sleep(Duration::from_millis(40));
        }

        Err(format!(
            "Timed out waiting for DroidDOM daemon on {} ({}): {}",
            serial,
            target_flavor.label(),
            last_err
        ))
    }

    pub fn try_dial(serial: &str, port: u16, flavor: RootFlavor) -> Result<Self, String> {
        Self::try_dial_with_timeout_and_hint(serial, port, flavor, 400, None)
    }

    fn try_dial_with_timeout_and_hint(
        serial: &str,
        port: u16,
        flavor: RootFlavor,
        connect_timeout_ms: u64,
        hw_serial_hint: Option<&str>,
    ) -> Result<Self, String> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(connect_timeout_ms))
            .map_err(|e| e.to_string())?;
        stream.set_nodelay(true).ok();
        stream
            .set_read_timeout(Some(Duration::from_millis(DEFAULT_SOCKET_READ_TIMEOUT_MS)))
            .ok();
        stream
            .set_write_timeout(Some(Duration::from_millis(4000)))
            .ok();
        let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let mut client = Self {
            serial: serial.to_string(),
            port,
            flavor,
            stream,
            reader: BufReader::new(reader_stream),
            invalidated: false,
        };

        // Authenticate immediately on TCP connect before sending any command (`TECH-P0-02`)
        if let Some(tok) = daemon_auth_token_with_hint(serial, hw_serial_hint) {
            let auth_resp = client.request_with_timeout(&format!("auth {}", tok), 2500)?;
            check_agent_ok(&auth_resp)
                .map_err(|e| format!("Daemon authentication failed on {}: {}", serial, e))?;
        }

        Ok(client)
    }

    fn invalidate(&mut self) {
        self.invalidated = true;
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    pub fn request_with_timeout(
        &mut self,
        cmd_line: &str,
        timeout_ms: u64,
    ) -> Result<String, String> {
        if self.invalidated {
            return Err(
                "DaemonClient socket was invalidated after an earlier I/O error or timeout; reconnect required"
                    .into(),
            );
        }

        let read_to = Duration::from_millis(timeout_ms.max(100));
        let write_to = Duration::from_millis(timeout_ms.clamp(500, 5000));
        self.stream.set_read_timeout(Some(read_to)).ok();
        self.stream.set_write_timeout(Some(write_to)).ok();

        if let Err(e) = self.stream.write_all(format!("{}\n", cmd_line).as_bytes()) {
            self.invalidate();
            return Err(format!("Socket write error: {}", e));
        }
        if let Err(e) = self.stream.flush() {
            self.invalidate();
            return Err(format!("Socket flush error: {}", e));
        }

        let mut resp = String::new();
        match self.reader.read_line(&mut resp) {
            Ok(0) => {
                self.invalidate();
                Err("Daemon closed connection".into())
            }
            Ok(_) => {
                // Restore default read timeout after custom-timeout request
                if timeout_ms != DEFAULT_SOCKET_READ_TIMEOUT_MS {
                    self.stream
                        .set_read_timeout(Some(Duration::from_millis(
                            DEFAULT_SOCKET_READ_TIMEOUT_MS,
                        )))
                        .ok();
                }
                Ok(resp.trim().to_string())
            }
            Err(e) => {
                // Invalidate socket immediately on read timeout/error so a late reply can never desync future calls (`TECH-P2-08`)
                self.invalidate();
                Err(format!("Socket read error: {}", e))
            }
        }
    }

    pub fn request(&mut self, cmd_line: &str) -> Result<String, String> {
        self.request_with_timeout(cmd_line, DEFAULT_SOCKET_READ_TIMEOUT_MS)
    }

    fn ping_value(&mut self) -> Result<Value, String> {
        let r = self.request_with_timeout("ping", 2500)?;
        let val = check_agent_ok(&r)?;
        if val.get("pong").and_then(|v| v.as_bool()) == Some(true) {
            Ok(val)
        } else {
            Err(format!("Unexpected ping response: {}", r))
        }
    }

    pub fn ping(&mut self) -> Result<(), String> {
        let _ = self.ping_value()?;
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AdbDeviceInfo {
    pub serial: String,
    pub state: String,     // "device" | "offline" | "unauthorized" | ...
    pub transport: String, // "usb" | "wifi"
    pub model: String,
    pub product: String,
    pub android_version: String,
    pub hw_serial: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AdbDeviceEntry {
    serial: String,
    state: String,
}

fn infer_transport(serial: &str) -> &'static str {
    if serial.contains(':') || serial.contains("._tcp") {
        "wifi"
    } else {
        "usb"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAdbDeviceRow {
    info: AdbDeviceInfo,
    transport_id: String,
}

fn parse_adb_devices_l_rows(stdout: &str) -> Vec<ParsedAdbDeviceRow> {
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*')
        {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        let serial = tokens[0];
        if validate_serial(serial).is_err() {
            continue;
        }
        let (state, meta_start) =
            if tokens[1] == "no" && tokens.get(2).copied() == Some("permissions") {
                ("no permissions".to_string(), 3)
            } else {
                (tokens[1].to_string(), 2)
            };

        let mut model = String::new();
        let mut product = String::new();
        let mut device_codename = String::new();
        let mut transport_id = String::new();
        for &tok in &tokens[meta_start..] {
            if let Some(val) = tok.strip_prefix("model:") {
                model = val.to_string();
            } else if let Some(val) = tok.strip_prefix("product:") {
                product = val.to_string();
            } else if let Some(val) = tok.strip_prefix("device:") {
                device_codename = val.to_string();
            } else if let Some(val) = tok.strip_prefix("transport_id:") {
                transport_id = val.to_string();
            }
        }
        if product.is_empty() && !device_codename.is_empty() {
            product = device_codename;
        }

        rows.push(ParsedAdbDeviceRow {
            info: AdbDeviceInfo {
                serial: serial.to_string(),
                state,
                transport: infer_transport(serial).to_string(),
                model,
                product,
                android_version: String::new(),
                hw_serial: String::new(),
            },
            transport_id,
        });
    }
    rows
}

#[cfg(test)]
fn parse_adb_devices_l_output(stdout: &str) -> Vec<AdbDeviceInfo> {
    parse_adb_devices_l_rows(stdout)
        .into_iter()
        .map(|r| r.info)
        .collect()
}

fn parse_device_meta_output(raw: &str) -> (String, String) {
    if let Some((ver, hw)) = raw.split_once('|') {
        (ver.trim().to_string(), hw.trim().to_string())
    } else {
        let mut lines = raw.lines();
        let ver = lines.next().map(str::trim).unwrap_or("").to_string();
        let hw = lines.next().map(str::trim).unwrap_or("").to_string();
        (ver, hw)
    }
}

fn fetch_device_meta_with_timeout(serial: &str, timeout_ms: u64) -> Option<(String, String)> {
    const META_CMD: &str = r#"v="$(getprop ro.build.version.release)"; s="$(getprop ro.serialno)"; if [ -z "$s" ] || [ "$s" = "unknown" ]; then s="$(getprop ro.boot.serialno)"; fi; printf '%s|%s\n' "$v" "$s""#;
    let out = run_adb_timeout(&["-s", serial, "shell", META_CMD], timeout_ms).ok()?;
    let (ver, hw) = parse_device_meta_output(&out);
    if ver.is_empty() && hw.is_empty() {
        None
    } else {
        Some((ver, hw))
    }
}

fn fetch_device_meta(serial: &str) -> Option<(String, String)> {
    fetch_device_meta_with_timeout(serial, 2500)
}

fn is_device_meta_entry_valid(
    serial: &str,
    entry: &CachedDeviceMeta,
    transport_id: &str,
    model: &str,
    product: &str,
    now: Instant,
) -> bool {
    if entry.transport_id != transport_id || entry.model != model || entry.product != product {
        return false;
    }
    if is_wireless_serial(serial)
        && now.saturating_duration_since(entry.cached_at) > WIRELESS_DEVICE_META_TTL
    {
        return false;
    }
    true
}

fn record_probed_hw_serial_in_cache(serial: &str, android_version: Option<&str>, hw_serial: &str) {
    if !is_verified_hw_serial(hw_serial) {
        return;
    }
    let cache = DEVICE_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = cache.lock() {
        let now = Instant::now();
        if let Some(existing) = guard.get_mut(serial)
            && existing.hw_serial == hw_serial
        {
            if let Some(v) = android_version
                && !v.is_empty()
            {
                existing.android_version = v.to_string();
            }
            existing.cached_at = now;
            return;
        }
        guard.insert(
            serial.to_string(),
            CachedDeviceMeta {
                transport_id: String::new(),
                model: String::new(),
                product: String::new(),
                android_version: android_version.unwrap_or("").to_string(),
                hw_serial: hw_serial.to_string(),
                cached_at: now,
            },
        );
    }
}

/// Returns the verified physical hardware serial (`ro.serialno` / `ro.boot.serialno`) for `serial`
/// using the in-memory metadata cache (honoring the 15s TTL for wireless serials) with a short
/// on-device probe fallback when uncached or expired (`X-BUG-P1-12`, `X-BUG-P1-14`).
pub fn resolve_hw_serial_cached_or_probe(serial: &str) -> Option<String> {
    let trimmed = serial.trim();
    if validate_serial(trimmed).is_err() {
        return None;
    }
    if let Some(cache) = DEVICE_META_CACHE.get()
        && let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(trimmed)
        && (!is_wireless_serial(trimmed)
            || Instant::now().saturating_duration_since(entry.cached_at)
                <= WIRELESS_DEVICE_META_TTL)
        && is_verified_hw_serial(&entry.hw_serial)
    {
        return Some(entry.hw_serial.clone());
    }

    let (ver, hw) = fetch_device_meta_with_timeout(trimmed, 1500)?;
    if !is_verified_hw_serial(&hw) {
        return None;
    }
    record_probed_hw_serial_in_cache(trimmed, Some(&ver), &hw);
    Some(hw)
}

/// Lists all attached ADB devices (`adb devices -l`) with transport/model/product metadata.
/// When `enrich_online` is true, populates cached `android_version` (`ro.build.version.release`)
/// and `hw_serial` (`ro.serialno`) for online devices (`state == "device"`), validating cached
/// entries by `(serial, transport_id, model, product)` and a 15s TTL for wireless serials (`X-BUG-P1-12`).
pub fn list_adb_devices_detailed(enrich_online: bool) -> Result<Vec<AdbDeviceInfo>, String> {
    let stdout = run_adb_timeout(&["devices", "-l"], 10_000)?;
    let mut rows = parse_adb_devices_l_rows(&stdout);

    let online_serials: HashSet<&str> = rows
        .iter()
        .filter(|r| r.info.state == "device")
        .map(|r| r.info.serial.as_str())
        .collect();

    if let Some(cache) = DEVICE_META_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        guard.retain(|k, _| online_serials.contains(k.as_str()));
    }

    if enrich_online {
        let cache = DEVICE_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let now = Instant::now();
        for row in &mut rows {
            if row.info.state != "device" {
                continue;
            }
            let cached = cache.lock().ok().and_then(|guard| {
                guard.get(&row.info.serial).and_then(|entry| {
                    if is_device_meta_entry_valid(
                        &row.info.serial,
                        entry,
                        &row.transport_id,
                        &row.info.model,
                        &row.info.product,
                        now,
                    ) {
                        Some((entry.android_version.clone(), entry.hw_serial.clone()))
                    } else {
                        None
                    }
                })
            });
            if let Some((ver, hw)) = cached {
                row.info.android_version = ver;
                row.info.hw_serial = hw;
            } else if let Some((ver, hw)) = fetch_device_meta(&row.info.serial) {
                if let Ok(mut guard) = cache.lock() {
                    guard.insert(
                        row.info.serial.clone(),
                        CachedDeviceMeta {
                            transport_id: row.transport_id.clone(),
                            model: row.info.model.clone(),
                            product: row.info.product.clone(),
                            android_version: ver.clone(),
                            hw_serial: hw.clone(),
                            cached_at: Instant::now(),
                        },
                    );
                }
                row.info.android_version = ver;
                row.info.hw_serial = hw;
            }
        }
    }

    Ok(rows.into_iter().map(|r| r.info).collect())
}

fn parse_adb_devices_output(stdout: &str) -> Vec<AdbDeviceEntry> {
    let mut entries = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*')
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let (Some(serial), Some(state)) = (parts.next(), parts.next()) {
            entries.push(AdbDeviceEntry {
                serial: serial.to_string(),
                state: state.to_string(),
            });
        }
    }
    entries
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveSerialError {
    pub code: &'static str,
    pub message: String,
    pub candidates: Vec<String>,
}

impl fmt::Display for ResolveSerialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ResolveSerialError {}

fn format_no_online_devices_error(entries: &[AdbDeviceEntry]) -> String {
    let unauthorized: Vec<&str> = entries
        .iter()
        .filter(|e| e.state == "unauthorized")
        .map(|e| e.serial.as_str())
        .collect();
    let offline: Vec<&str> = entries
        .iter()
        .filter(|e| e.state == "offline")
        .map(|e| e.serial.as_str())
        .collect();
    let others: Vec<String> = entries
        .iter()
        .filter(|e| !matches!(e.state.as_str(), "device" | "unauthorized" | "offline"))
        .map(|e| format!("{} ({})", e.serial, e.state))
        .collect();

    let mut hints = Vec::new();
    if !unauthorized.is_empty() {
        hints.push(format!(
            "unauthorized device(s) [{}]: unlock the phone and accept the 'Allow USB debugging' RSA prompt",
            unauthorized.join(", ")
        ));
    }
    if !offline.is_empty() {
        hints.push(format!(
            "offline device(s) [{}]: replug the USB cable or run `adb kill-server && adb start-server`",
            offline.join(", ")
        ));
    }
    if !others.is_empty() {
        hints.push(format!("non-ready device(s) [{}]", others.join(", ")));
    }

    if hints.is_empty() {
        "No online ADB devices found (`adb devices`). Connect an Android device with USB debugging enabled, or pair/connect wirelessly with `droiddom wifi pair <ip:port> <code>` and `droiddom wifi connect <ip:port>`.".into()
    } else {
        format!("No online ADB devices available — {}.", hints.join("; "))
    }
}

fn resolve_from_device_entries_detailed(
    entries: &[AdbDeviceEntry],
) -> Result<String, ResolveSerialError> {
    let online: Vec<&str> = entries
        .iter()
        .filter(|e| e.state == "device")
        .map(|e| e.serial.as_str())
        .collect();

    match online.len() {
        0 => {
            let unauthorized: Vec<String> = entries
                .iter()
                .filter(|e| e.state == "unauthorized")
                .map(|e| e.serial.clone())
                .collect();
            let offline: Vec<String> = entries
                .iter()
                .filter(|e| e.state == "offline")
                .map(|e| e.serial.clone())
                .collect();
            let others: Vec<String> = entries
                .iter()
                .filter(|e| !matches!(e.state.as_str(), "device" | "unauthorized" | "offline"))
                .map(|e| e.serial.clone())
                .collect();
            let message = format_no_online_devices_error(entries);
            let (code, candidates) = if !unauthorized.is_empty() {
                ("DEVICE_UNAUTHORIZED", unauthorized)
            } else if !offline.is_empty() {
                ("DEVICE_OFFLINE", offline)
            } else {
                ("NO_ONLINE_DEVICE", others)
            };
            Err(ResolveSerialError {
                code,
                message,
                candidates,
            })
        }
        1 => {
            validate_serial(online[0]).map_err(|message| ResolveSerialError {
                code: "INVALID_SERIAL",
                message,
                candidates: Vec::new(),
            })?;
            Ok(online[0].to_string())
        }
        _ => Err(ResolveSerialError {
            code: "MULTIPLE_DEVICES",
            message: format!(
                "Multiple online ADB devices found: [{}]. Specify a target with CLI `-s <serial>`, MCP `serial` parameter, or `DROIDDOM_SERIAL=<serial>`.",
                online.join(", ")
            ),
            candidates: online.into_iter().map(str::to_string).collect(),
        }),
    }
}

#[cfg(test)]
fn resolve_serial_against_entries(
    entries: &[AdbDeviceEntry],
    explicit_opt: Option<&str>,
) -> Result<String, ResolveSerialError> {
    if let Some(raw) = explicit_opt
        && !raw.trim().is_empty()
    {
        let target = raw.trim();
        validate_serial(target).map_err(|message| ResolveSerialError {
            code: "INVALID_SERIAL",
            message,
            candidates: Vec::new(),
        })?;
        if let Some(entry) = entries.iter().find(|e| e.serial == target) {
            return match entry.state.as_str() {
                "device" => Ok(target.to_string()),
                "unauthorized" => Err(ResolveSerialError {
                    code: "DEVICE_UNAUTHORIZED",
                    message: format!(
                        "Device '{}' is unauthorized: unlock the phone and accept the 'Allow USB debugging' RSA prompt.",
                        target
                    ),
                    candidates: vec![target.to_string()],
                }),
                "offline" => Err(ResolveSerialError {
                    code: "DEVICE_OFFLINE",
                    message: format!(
                        "Device '{}' is offline: replug the USB cable or run `adb kill-server && adb start-server`.",
                        target
                    ),
                    candidates: vec![target.to_string()],
                }),
                other => Err(ResolveSerialError {
                    code: "NO_ONLINE_DEVICE",
                    message: format!("Device '{}' is not online (state: {}).", target, other),
                    candidates: vec![target.to_string()],
                }),
            };
        }
        let online_candidates: Vec<String> = entries
            .iter()
            .filter(|e| e.state == "device")
            .map(|e| e.serial.clone())
            .collect();
        return Err(ResolveSerialError {
            code: "DEVICE_NOT_FOUND",
            message: if online_candidates.is_empty() {
                format!(
                    "Requested device '{}' not found in `adb devices` (no online devices attached).",
                    target
                )
            } else {
                format!(
                    "Requested device '{}' not found in `adb devices` (online candidates: [{}]).",
                    target,
                    online_candidates.join(", ")
                )
            },
            candidates: online_candidates,
        });
    }
    resolve_from_device_entries_detailed(entries)
}

#[cfg(test)]
fn resolve_from_device_entries(entries: &[AdbDeviceEntry]) -> Result<String, String> {
    resolve_from_device_entries_detailed(entries).map_err(|e| e.message)
}

fn list_adb_device_entries() -> Result<Vec<AdbDeviceEntry>, String> {
    let raw = run_adb_raw_timeout(&["devices"], 10_000)?;
    let stdout = String::from_utf8_lossy(&raw.stdout);
    let stderr = String::from_utf8_lossy(&raw.stderr).trim().to_string();
    if !raw.success {
        return Err(if stderr.is_empty() {
            format!(
                "`adb devices` failed with status {}",
                raw.status_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".into())
            )
        } else {
            format!("`adb devices` failed: {}", stderr)
        });
    }
    Ok(parse_adb_devices_output(&stdout))
}

pub fn list_online_serials() -> Result<Vec<String>, String> {
    let entries = list_adb_device_entries()?;
    Ok(entries
        .into_iter()
        .filter(|e| e.state == "device" && validate_serial(&e.serial).is_ok())
        .map(|e| e.serial)
        .collect())
}

/// Resolves the target ADB serial, returning structured machine-readable error codes
/// (`NO_ONLINE_DEVICE`, `MULTIPLE_DEVICES`, `DEVICE_UNAUTHORIZED`, `DEVICE_OFFLINE`,
/// `INVALID_SERIAL`, `DEVICE_NOT_FOUND`) and candidate serials (`X-BUG-P1-28`, `X-P2-01`).
pub fn resolve_serial_detailed(serial_opt: Option<&str>) -> Result<String, ResolveSerialError> {
    if let Some(s) = serial_opt
        && !s.trim().is_empty()
    {
        let trimmed = s.trim();
        validate_serial(trimmed).map_err(|message| ResolveSerialError {
            code: "INVALID_SERIAL",
            message,
            candidates: Vec::new(),
        })?;
        return Ok(trimmed.to_string());
    }
    if let Ok(env_s) = env::var("DROIDDOM_SERIAL")
        && !env_s.trim().is_empty()
    {
        let trimmed = env_s.trim();
        validate_serial(trimmed).map_err(|message| ResolveSerialError {
            code: "INVALID_SERIAL",
            message,
            candidates: Vec::new(),
        })?;
        return Ok(trimmed.to_string());
    }
    let entries = list_adb_device_entries().map_err(|message| ResolveSerialError {
        code: "NO_ONLINE_DEVICE",
        message,
        candidates: Vec::new(),
    })?;
    resolve_from_device_entries_detailed(&entries)
}

pub fn resolve_serial(serial_opt: Option<&str>) -> Result<String, String> {
    resolve_serial_detailed(serial_opt).map_err(|e| e.message)
}

pub fn probe_root_flavor(serial: &str) -> RootFlavor {
    if validate_serial(serial).is_err() {
        return RootFlavor::UnrootedShell;
    }

    let cache = ROOT_FLAVOR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&cached) = guard.get(serial)
    {
        return cached;
    }

    let detected = probe_root_flavor_uncached(serial);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(serial.to_string(), detected);
    }
    detected
}

fn probe_root_flavor_uncached(serial: &str) -> RootFlavor {
    if let Ok(out) = run_adb_timeout(&["-s", serial, "shell", "id"], 3500)
        && out.contains("uid=0")
    {
        return RootFlavor::DirectAdbRoot;
    }
    if let Ok(out) = run_adb_timeout(
        &[
            "-s",
            serial,
            "shell",
            "if command -v timeout >/dev/null 2>&1; then timeout 3 su -c id; else su -c id; fi",
        ],
        4200,
    ) && out.contains("uid=0")
    {
        return RootFlavor::SuDashC;
    }
    if let Ok(out) = run_adb_timeout(
        &[
            "-s",
            serial,
            "shell",
            "if command -v timeout >/dev/null 2>&1; then timeout 3 su 0 sh -c id; else su 0 sh -c id; fi",
        ],
        4200,
    ) && out.contains("uid=0")
    {
        return RootFlavor::SuZeroSh;
    }
    RootFlavor::UnrootedShell
}

fn remote_jar_matches_embedded(serial: &str) -> bool {
    let check_cmd = format!(
        "stat -c %s {} 2>/dev/null; echo '|'; cat {} 2>/dev/null || true",
        REMOTE_JAR_PATH, REMOTE_FP_PATH
    );
    let Ok(out) = run_adb_timeout(&["-s", serial, "shell", &check_cmd], 4000) else {
        return false;
    };
    let Some((size_part, fp_part)) = out.split_once('|') else {
        return false;
    };
    size_part.trim().parse::<usize>().ok() == Some(EMBEDDED_AGENT_JAR.len())
        && fp_part.trim() == agent_jar_fingerprint()
}

pub fn find_existing_forward_port(serial: &str) -> Option<u16> {
    find_forward_for_target(serial, DEVICE_TCP_TARGET)
}

fn list_forwards_for_target(serial: &str, remote_target: &str) -> Vec<u16> {
    if validate_serial(serial).is_err() {
        return Vec::new();
    }
    let Ok(text) = run_adb_timeout(&["-s", serial, "forward", "--list"], 4000) else {
        return Vec::new();
    };
    let mut ports = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3
            && parts[0] == serial
            && parts[2] == remote_target
            && let Some(port_str) = parts[1].strip_prefix("tcp:")
            && let Ok(p) = port_str.parse::<u16>()
        {
            ports.push(p);
        }
    }
    ports
}

fn find_forward_for_target(serial: &str, remote_target: &str) -> Option<u16> {
    list_forwards_for_target(serial, remote_target)
        .into_iter()
        .next()
}

fn prune_forwards_for_target(serial: &str, remote_target: &str) {
    for p in list_forwards_for_target(serial, remote_target) {
        let _ = run_adb_timeout(
            &["-s", serial, "forward", "--remove", &format!("tcp:{}", p)],
            3000,
        );
    }
}

fn setup_adb_forward_target(serial: &str, remote_target: &str) -> Result<u16, String> {
    validate_serial(serial)?;
    prune_forwards_for_target(serial, remote_target);
    let port_str = run_adb_timeout(&["-s", serial, "forward", "tcp:0", remote_target], 5000)
        .map_err(|e| format!("adb forward error: {}", e))?;
    port_str
        .trim()
        .parse::<u16>()
        .map_err(|e| format!("Failed to parse forwarded port '{}': {}", port_str, e))
}

fn setup_adb_forward(serial: &str) -> Result<u16, String> {
    setup_adb_forward_target(serial, DEVICE_TCP_TARGET)
}

fn is_local_port_listening(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    // Non-intrusive check: if we CAN bind 127.0.0.1:<port>, no ADB forward listener is active there.
    // Unlike TcpStream::connect, this never opens a socket to the phone's video server (tcp:27919).
    TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).is_err()
}

pub fn ensure_video_forward_port(serial: &str) -> Result<u16, String> {
    validate_serial(serial)?;
    if let Some(existing) = find_forward_for_target(serial, DEVICE_VIDEO_TCP_TARGET)
        && is_local_port_listening(existing)
    {
        return Ok(existing);
    }
    setup_adb_forward_target(serial, DEVICE_VIDEO_TCP_TARGET)
}

/// Forces a fresh ADB TCP forward for the device's H.264 video port (`tcp:27919`), pruning stale forwards first.
#[allow(dead_code)]
pub fn reset_video_forward_port(serial: &str) -> Result<u16, String> {
    setup_adb_forward_target(serial, DEVICE_VIDEO_TCP_TARGET)
}

fn clear_device_local_caches(serial: &str) {
    if let Some(cache) = ROOT_FLAVOR_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        guard.remove(serial);
    }
    if let Some(cache) = DEVICE_META_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        guard.remove(serial);
    }
    if validate_serial(serial).is_ok() {
        let _ = fs::remove_file(fastpath_cache_file(serial));
        let _ = fs::remove_file(token_file_path(serial));
        let _ = fs::remove_file(legacy_temp_fastpath_file(serial));
        let _ = fs::remove_file(legacy_temp_token_file_path(serial));
    }
}

fn list_all_forwards_for_serial_fast(serial: &str, timeout_ms: u64) -> Vec<u16> {
    if validate_serial(serial).is_err() {
        return Vec::new();
    }
    let Ok(text) = run_adb_timeout(&["forward", "--list"], timeout_ms) else {
        return Vec::new();
    };
    let mut ports = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3
            && parts[0] == serial
            && (parts[2] == DEVICE_TCP_TARGET || parts[2] == DEVICE_VIDEO_TCP_TARGET)
            && let Some(port_str) = parts[1].strip_prefix("tcp:")
            && let Ok(p) = port_str.parse::<u16>()
        {
            ports.push(p);
        }
    }
    ports
}

/// Clears cached root flavor, device metadata, fast-path connection JSON, daemon auth token,
/// and stale ADB TCP forwards for `serial` so a hot-plug reconnect establishes a clean session.
pub fn invalidate_device_caches(serial: &str) {
    let trimmed = serial.trim();
    if trimmed.is_empty() {
        return;
    }
    clear_device_local_caches(trimmed);
    if validate_serial(trimmed).is_err() {
        return;
    }
    for p in list_all_forwards_for_serial_fast(trimmed, 1200) {
        let port_spec = format!("tcp:{}", p);
        if run_adb_timeout(&["-s", trimmed, "forward", "--remove", &port_spec], 1000).is_err() {
            let _ = run_adb_timeout(&["forward", "--remove", &port_spec], 1000);
        }
    }
}

fn clear_device_local_caches_if_port_matches(serial: &str, expected_port: u16) -> bool {
    if validate_serial(serial).is_err() {
        return false;
    }
    let fast_path = fastpath_cache_file(serial);
    let matches_port = fs::read_to_string(&fast_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<FastPathConnEntry>(&raw).ok())
        .is_some_and(|entry| entry.serial == serial && entry.port == expected_port);
    if matches_port {
        clear_device_local_caches(serial);
    }
    matches_port
}

/// Port-scoped cache invalidation (`X-BUG-P1-13`): when `expected_forward_port` is `Some(port)`,
/// ONLY removes `fastconn`/local caches matching `port` and ONLY removes the ADB forward on `port`,
/// so a stale recovery thread can never wipe a newer session's freshly established forward/token.
/// When `expected_forward_port` is `None`, falls back to full `invalidate_device_caches(serial)`.
pub fn invalidate_device_caches_for_port(serial: &str, expected_forward_port: Option<u16>) {
    let Some(exp_port) = expected_forward_port else {
        invalidate_device_caches(serial);
        return;
    };
    let trimmed = serial.trim();
    if trimmed.is_empty() || validate_serial(trimmed).is_err() {
        return;
    }
    let _ = clear_device_local_caches_if_port_matches(trimmed, exp_port);
    for p in list_all_forwards_for_serial_fast(trimmed, 1200) {
        if p == exp_port {
            let port_spec = format!("tcp:{}", p);
            if run_adb_timeout(&["-s", trimmed, "forward", "--remove", &port_spec], 1000).is_err() {
                let _ = run_adb_timeout(&["forward", "--remove", &port_spec], 1000);
            }
        }
    }
}

fn push_embedded_jar(serial: &str) -> Result<(), String> {
    let safe_serial = sanitize_serial_for_filename(serial);
    let fp = agent_jar_fingerprint();
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path: PathBuf = private_state_dir().join(format!(
        "droiddom-agent-{}-{}-{}-{}.jar",
        fp,
        safe_serial,
        std::process::id(),
        seq
    ));
    atomic_write_file(&tmp_path, EMBEDDED_AGENT_JAR)?;

    let push_res = run_adb_os_timeout(
        &[
            OsStr::new("-s"),
            OsStr::new(serial),
            OsStr::new("push"),
            tmp_path.as_os_str(),
            OsStr::new(REMOTE_JAR_PATH),
        ],
        20_000,
    );
    let _ = fs::remove_file(&tmp_path);
    push_res.map_err(|e| format!("adb push failed: {}", e))?;

    let write_fp_cmd = format!("printf '%s' '{}' > {}", fp, REMOTE_FP_PATH);
    let _ = run_adb_timeout(&["-s", serial, "shell", &write_fp_cmd], 4000);
    Ok(())
}

fn wrap_direct_root_shell_drop(inner_cmd: &str) -> String {
    let escaped = inner_cmd.replace('\'', "'\\''");
    // Drop from `adbd` uid=0 (`DirectAdbRoot`) to genuine Android `shell (uid=2000)` with
    // standard ADB shell supplementary groups (`input`, `log`, `adb`, `sdcard_rw`, `sdcard_r`,
    // `inet`, `readproc`) and `u:r:shell:s0` SELinux domain so `--privilege shell` enforces a
    // true unrooted execution boundary even on KernelSU / AOSP `adb root` devices.
    format!(
        "if su -g 2000 -G 1004 -G 1007 -G 1011 -G 1015 -G 1028 -G 3003 -G 3009 -Z u:r:shell:s0 --ksu-no-new-privs 2000 -c true >/dev/null 2>&1; then \
            su -g 2000 -G 1004 -G 1007 -G 1011 -G 1015 -G 1028 -G 3003 -G 3009 -Z u:r:shell:s0 --ksu-no-new-privs 2000 -c '{0}'; \
         elif su -g 2000 -G 1004 -G 1007 -G 1011 -G 1015 -G 1028 -G 3003 -G 3009 -Z u:r:shell:s0 2000 -c true >/dev/null 2>&1; then \
            su -g 2000 -G 1004 -G 1007 -G 1011 -G 1015 -G 1028 -G 3003 -G 3009 -Z u:r:shell:s0 2000 -c '{0}'; \
         elif su 2000,1004,1007,1011,1015,1028,3003,3009 sh -c true >/dev/null 2>&1; then \
            su 2000,1004,1007,1011,1015,1028,3003,3009 sh -c '{0}'; \
         else \
            su 2000 -c '{0}'; \
         fi",
        escaped
    )
}

fn build_daemon_launch_cmd(
    target_flavor: RootFlavor,
    detected_flavor: RootFlavor,
    inner_start: &str,
) -> String {
    if !target_flavor.is_root() && detected_flavor == RootFlavor::DirectAdbRoot {
        wrap_direct_root_shell_drop(inner_start)
    } else {
        target_flavor.wrap_shell_cmd(inner_start)
    }
}

fn spawn_remote_daemon(serial: &str, flavor: RootFlavor, auth_token: &str) -> Result<(), String> {
    // Always use highest available privilege to clean up any prior daemon (e.g. switching root -> shell)
    let cleanup_flavor = probe_root_flavor(serial);
    let kill_inner = if !flavor.is_root() && cleanup_flavor.is_root() {
        format!(
            "pkill -f '[d]ev\\.droiddom\\.agent\\.Main' >/dev/null 2>&1 || true; chmod 644 {} 2>/dev/null || true; rm -f /data/local/tmp/droiddom-shell.log 2>/dev/null || true",
            REMOTE_JAR_PATH
        )
    } else {
        "pkill -f '[d]ev\\.droiddom\\.agent\\.Main' >/dev/null 2>&1 || true".to_string()
    };
    let _ = run_adb_timeout(
        &[
            "-s",
            serial,
            "shell",
            &cleanup_flavor.wrap_shell_cmd(&kill_inner),
        ],
        4000,
    );

    let inner_start = if flavor.is_root() {
        format!(
            "DROIDDOM_TOKEN={} CLASSPATH={} nohup app_process / dev.droiddom.agent.Main >/data/local/tmp/droiddom-root.log 2>&1 </dev/null &",
            auth_token, REMOTE_JAR_PATH
        )
    } else {
        format!(
            "DROIDDOM_TOKEN={} ANDROID_DATA=/data/local/tmp CLASSPATH={} nohup app_process / dev.droiddom.agent.Main >/data/local/tmp/droiddom-shell.log 2>&1 </dev/null &",
            auth_token, REMOTE_JAR_PATH
        )
    };

    let wrapped = build_daemon_launch_cmd(flavor, cleanup_flavor, &inner_start);
    let adb = resolve_adb_binary()?;
    let mut cmd = Command::new(&adb.path);
    apply_no_window(&mut cmd);
    let mut child = cmd
        .args(["-s", serial, "shell", &wrapped])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed spawning remote daemon: {}", e))?;

    thread::sleep(Duration::from_millis(120));
    match child.try_wait() {
        Ok(Some(st)) if !st.success() => {
            return Err(format!("Remote daemon launch exited with {}", st));
        }
        Ok(Some(_)) => {}
        Ok(None) | Err(_) => {
            // Reap detached `adb shell` wrapper in background without blocking cold-start polling
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
    Ok(())
}

/// Applies safe, reversible Android 14-17 test-fleet tuning on rooted devices:
/// - Disables Android 12-17 PhantomProcessKiller throttling for multi-agent sessions
/// - Enables Xiaomi HyperOS `persist.security.adbinput=1` if running on Xiaomi/Redmi
pub fn apply_oem_fleet_tuning(serial: &str, flavor: RootFlavor) -> Result<Vec<String>, String> {
    validate_serial(serial)?;
    if !flavor.is_root() {
        return Err("`--fix-oem` requires a rooted device (`su` or `adb root`).".into());
    }
    let mut applied = Vec::new();
    let cmds = [
        (
            "Disable Android 12-17 PhantomProcessKiller",
            "settings put global settings_enable_monitor_phantom_procs false && device_config set_sync_disabled_for_tests persistent && device_config put activity_manager max_phantom_processes 2147483647",
        ),
        (
            "Enable HyperOS/MIUI ADB Input (if applicable)",
            "if [ -n \"$(getprop ro.miui.ui.version.name)$(getprop ro.mi.os.version.name)\" ]; then setprop persist.security.adbinput 1; fi",
        ),
    ];

    for (desc, inner) in cmds {
        if run_adb_timeout(
            &["-s", serial, "shell", &flavor.wrap_shell_cmd(inner)],
            5000,
        )
        .is_ok()
        {
            applied.push(desc.to_string());
        }
    }
    Ok(applied)
}

fn remove_forwards_for_target_checked(
    serial: &str,
    remote_target: &str,
) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    for p in list_forwards_for_target(serial, remote_target) {
        let spec = format!("tcp:{}", p);
        if let Err(e1) = run_adb_timeout(&["-s", serial, "forward", "--remove", &spec], 3000)
            && let Err(e2) = run_adb_timeout(&["forward", "--remove", &spec], 3000)
        {
            errs.push(format!(
                "failed removing forward {} -> {} ({}; fallback: {})",
                spec, remote_target, e1, e2
            ));
        }
    }
    let remaining = list_forwards_for_target(serial, remote_target);
    if !remaining.is_empty() {
        let ports: Vec<String> = remaining.iter().map(|p| format!("tcp:{}", p)).collect();
        errs.push(format!(
            "ADB forward(s) [{}] -> {} still active after removal",
            ports.join(", "),
            remote_target
        ));
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

fn verify_stop_shell_output(stdout: &str) -> Result<(), String> {
    if stdout.lines().any(|l| l.trim() == "DROIDDOM_STILL_RUNNING") {
        return Err(
            "remote daemon process dev.droiddom.agent.Main is still running after pkill".into(),
        );
    }
    if stdout.lines().any(|l| l.trim() == "DROIDDOM_STOPPED") {
        return Ok(());
    }
    let preview: String = stdout.trim().chars().take(120).collect();
    Err(format!(
        "could not verify remote daemon process exit (unexpected shell output: {:?})",
        preview
    ))
}

pub fn stop_daemon(serial_opt: Option<&str>) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let hw_serial =
        cached_hw_serial_local_only(&serial).or_else(|| resolve_hw_serial_cached_or_probe(&serial));
    let flavor = probe_root_flavor(&serial);
    let mut errors: Vec<String> = Vec::new();
    let mut quit_err: Option<String> = None;

    if let Some(port) = find_existing_forward_port(&serial) {
        match DaemonClient::try_dial(&serial, port, flavor) {
            Ok(mut client) => match client.request_with_timeout("quit", 2000) {
                Ok(resp) => {
                    if let Err(e) = check_agent_ok(&resp) {
                        quit_err = Some(format!("graceful quit RPC rejected: {}", e));
                    } else {
                        thread::sleep(Duration::from_millis(120));
                    }
                }
                Err(e) if e.contains("Daemon closed connection") => {
                    // Clean EOF as the daemon exits on `quit`.
                    thread::sleep(Duration::from_millis(120));
                }
                Err(e) => {
                    quit_err = Some(format!("graceful quit RPC failed: {}", e));
                }
            },
            Err(e) => {
                quit_err = Some(format!("could not dial warm daemon for quit: {}", e));
            }
        }
    }

    if let Err(mut fwd_errs) = remove_forwards_for_target_checked(&serial, DEVICE_TCP_TARGET) {
        errors.append(&mut fwd_errs);
    }
    if let Err(mut vid_errs) = remove_forwards_for_target_checked(&serial, DEVICE_VIDEO_TCP_TARGET)
    {
        errors.append(&mut vid_errs);
    }

    let stop_and_verify_inner = "\
        if (ps -A -o ARGS 2>/dev/null || ps -ef 2>/dev/null || ps 2>/dev/null) | grep -q '[d]ev\\.droiddom\\.agent\\.Main'; then \
            pkill -f '[d]ev\\.droiddom\\.agent\\.Main' 2>/dev/null || true; \
            sleep 0.25; \
            if (ps -A -o ARGS 2>/dev/null || ps -ef 2>/dev/null || ps 2>/dev/null) | grep -q '[d]ev\\.droiddom\\.agent\\.Main'; then \
                pkill -9 -f '[d]ev\\.droiddom\\.agent\\.Main' 2>/dev/null || true; \
                sleep 0.2; \
            fi; \
        fi; \
        if (ps -A -o ARGS 2>/dev/null || ps -ef 2>/dev/null || ps 2>/dev/null) | grep -q '[d]ev\\.droiddom\\.agent\\.Main'; then \
            echo DROIDDOM_STILL_RUNNING; \
        else \
            echo DROIDDOM_STOPPED; \
        fi";
    let kill_cmd = flavor.wrap_shell_cmd(stop_and_verify_inner);
    match run_adb_timeout(&["-s", &serial, "shell", &kill_cmd], 6000) {
        Ok(out) => {
            if let Err(verify_err) = verify_stop_shell_output(&out) {
                if let Some(qe) = quit_err.take() {
                    errors.push(qe);
                }
                errors.push(verify_err);
            }
        }
        Err(shell_err) => {
            if let Some(qe) = quit_err.take() {
                errors.push(qe);
            }
            errors.push(format!("remote daemon stop shell failed: {}", shell_err));
        }
    }

    clear_device_local_caches(&serial);
    if let Some(hw) = hw_serial.as_deref()
        && hw != serial
        && is_verified_hw_serial(hw)
    {
        let _ = fs::remove_file(token_file_path(hw));
    }
    let _ = fs::remove_file(legacy_default_fastpath_file());

    if !errors.is_empty() {
        return Err(format!(
            "Failed cleanly stopping daemon on {}: {}",
            serial,
            errors.join("; ")
        ));
    }
    Ok(serial)
}

#[allow(dead_code)]
pub fn state_cache_path(serial: &str) -> PathBuf {
    private_state_dir().join(format!(
        "droiddom_refs_{}.json",
        sanitize_serial_for_filename(serial)
    ))
}

pub fn state_cache_path_for_scope(serial: &str, scope: &str) -> PathBuf {
    let safe_serial = sanitize_serial_for_filename(serial);
    let safe_scope = sanitize_serial_for_filename(scope);
    private_state_dir().join(format!("droiddom_refs_{}_{}.json", safe_serial, safe_scope))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_serial_rules() {
        assert!(validate_serial("R5CR123456A").is_ok());
        assert!(validate_serial("192.168.1.5:5555").is_ok());
        assert!(validate_serial("emulator-5554").is_ok());
        assert!(validate_serial("adb-R5CR123-abc._adb-tls-connect._tcp").is_ok());
        assert!(validate_serial("[::1]:5555").is_ok());
        assert!(validate_serial("[fe80::1]:5555").is_ok());
        assert!(validate_serial("[2001:db8::dead:beef]:37245").is_ok());
        assert!(validate_serial("[::ffff:192.168.1.5]:5555").is_ok());

        assert!(validate_serial("").is_err());
        assert!(validate_serial("-s").is_err());
        assert!(validate_serial("-bad").is_err());
        assert!(validate_serial("a b").is_err());
        assert!(validate_serial("x'; Start-Process calc; '").is_err());
        assert!(validate_serial("dev;reboot").is_err());
        assert!(validate_serial("dev$(id)").is_err());
        assert!(validate_serial(&"a".repeat(65)).is_err());
        assert!(validate_serial("[::1]").is_err());
        assert!(validate_serial("[::1]:0").is_err());
        assert!(validate_serial("[::1]:abc").is_err());
        assert!(validate_serial("[::1]:5555;id").is_err());
        assert!(validate_serial("[notipv6]:5555").is_err());
        assert!(validate_serial("[]:5555").is_err());
        assert!(validate_serial("foo[1]:5555").is_err());
    }

    #[test]
    fn test_sanitize_serial_for_filename() {
        assert_eq!(
            sanitize_serial_for_filename("192.168.1.5:5555"),
            "192.168.1.5_5555"
        );
        assert_eq!(
            sanitize_serial_for_filename("emulator-5554"),
            "emulator-5554"
        );
        assert_eq!(sanitize_serial_for_filename("  "), "unknown");
        assert!(!sanitize_serial_for_filename("../evil:1").contains(".."));
        assert!(!sanitize_serial_for_filename("../evil:1").contains(':'));
        assert!(!sanitize_serial_for_filename("../evil:1").contains('/'));
    }

    #[test]
    fn test_sha256_and_jar_fingerprint() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_prefix16_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223"
        );
        let fp = agent_jar_fingerprint();
        assert_eq!(fp.len(), 32);
        assert!(fp.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(fp, agent_jar_fingerprint());
    }

    #[test]
    fn test_private_state_dir_resolution() {
        let win_lad = private_state_dir_from(
            true,
            Some(r"C:\Users\dev\AppData\Local"),
            Some(r"C:\Users\dev"),
            None,
            None,
            1000,
        );
        assert_eq!(
            win_lad,
            PathBuf::from(r"C:\Users\dev\AppData\Local")
                .join("droiddom")
                .join("state")
        );

        let unix_xdg = private_state_dir_from(
            false,
            None,
            None,
            Some("/run/user/1000"),
            Some("/home/dev"),
            1000,
        );
        assert_eq!(unix_xdg, PathBuf::from("/run/user/1000").join("droiddom"));

        let unix_home = private_state_dir_from(false, None, None, None, Some("/home/dev"), 1000);
        assert_eq!(
            unix_home,
            PathBuf::from("/home/dev").join(".droiddom").join("state")
        );

        let state_dir = private_state_dir();
        assert!(state_dir.is_dir());
        assert!(token_file_path("DEV1").starts_with(&state_dir));
        assert!(fastpath_cache_file("DEV1").starts_with(&state_dir));
        assert!(state_cache_path_for_scope("DEV1", "mcp").starts_with(&state_dir));
    }

    #[test]
    fn test_check_agent_ok_variants() {
        let ok = check_agent_ok(r#"{"ok":true,"pong":true,"serial":"ABC"}"#).unwrap();
        assert_eq!(ok.get("serial").and_then(|v| v.as_str()), Some("ABC"));

        let err = check_agent_ok(r#"{"ok":false,"err":"AUTH_REQUIRED"}"#).unwrap_err();
        assert!(err.contains("AUTH_REQUIRED"));

        let stale =
            check_agent_ok(r#"{"ok":false,"err":"STALE_REF","expectedEpoch":5,"gotEpoch":3}"#)
                .unwrap_err();
        assert!(stale.contains("STALE_REF"));
        assert!(stale.contains("expected=5"));
        assert!(stale.contains("got=3"));

        assert!(check_agent_ok(r#"{"pong":true}"#).is_err());
        assert!(check_agent_ok("not json").is_err());
    }

    #[test]
    fn test_parse_adb_devices_and_multi_device_diagnostics() {
        let raw = "\
List of devices attached
R5CR001\tunauthorized
192.168.1.8:5555\toffline
";
        let entries = parse_adb_devices_output(raw);
        assert_eq!(entries.len(), 2);
        let err = resolve_from_device_entries(&entries).unwrap_err();
        assert!(err.contains("unauthorized"));
        assert!(err.contains("RSA"));
        assert!(err.contains("offline"));
        assert!(err.contains("adb kill-server"));

        let multi =
            parse_adb_devices_output("List of devices attached\nDEV_A\tdevice\nDEV_B\tdevice\n");
        let multi_err = resolve_from_device_entries(&multi).unwrap_err();
        assert!(multi_err.contains("DEV_A"));
        assert!(multi_err.contains("DEV_B"));
        assert!(multi_err.contains("-s <serial>"));
        assert!(multi_err.contains("MCP `serial`"));
        assert!(multi_err.contains("DROIDDOM_SERIAL"));

        let single = parse_adb_devices_output("List of devices attached\nDEV_ONLY\tdevice\n");
        assert_eq!(resolve_from_device_entries(&single).unwrap(), "DEV_ONLY");
    }

    #[test]
    fn test_state_cache_path_for_scope_and_atomic_write() {
        let p = state_cache_path_for_scope("192.168.1.5:5555", "mcp");
        let fname = p.file_name().unwrap().to_string_lossy();
        assert_eq!(fname, "droiddom_refs_192.168.1.5_5555_mcp.json");

        let tmp = env::temp_dir().join(format!("droiddom_atomic_test_{}.txt", std::process::id()));
        atomic_write_file(&tmp, b"first").unwrap();
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "first");
        atomic_write_file(&tmp, b"second").unwrap();
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "second");
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_generate_daemon_token_format() {
        let t1 = generate_daemon_token();
        let t2 = generate_daemon_token();
        assert_eq!(t1.len(), 32);
        assert_eq!(t2.len(), 32);
        assert!(t1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(t1, t2);
    }

    #[test]
    fn test_verify_ping_identity_and_socket_invalidation_on_timeout() {
        let ok_ping: Value = serde_json::from_str(
            r#"{"ok":true,"pong":true,"serial":"R5CR001","agentVersion":"0.3"}"#,
        )
        .unwrap();
        assert!(verify_ping_identity("R5CR001", &ok_ping, Some("R5CR001"), Some("0.3")).is_ok());
        assert!(verify_ping_identity("R5CR001", &ok_ping, Some("OTHER"), Some("0.3")).is_err());
        assert!(verify_ping_identity("R5CR999", &ok_ping, None, None).is_err());
        assert!(verify_ping_identity("192.168.1.5:5555", &ok_ping, Some("R5CR001"), None).is_ok());
        assert!(verify_ping_identity("192.168.1.5:5555", &ok_ping, Some("WRONG"), None).is_err());

        // Verify socket is invalidated after a read timeout so stale replies cannot desync future requests
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let _bytes_read = std::io::Read::read(&mut sock, &mut buf).unwrap_or(0);
            // Hold connection open past client's 120ms timeout without replying
            thread::sleep(Duration::from_millis(350));
        });

        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let reader_stream = stream.try_clone().unwrap();
        let mut client = DaemonClient {
            serial: "TESTDEV".into(),
            port,
            flavor: RootFlavor::UnrootedShell,
            stream,
            reader: BufReader::new(reader_stream),
            invalidated: false,
        };
        assert!(client.request_with_timeout("ping", 120).is_err());
        assert!(client.invalidated);
        let second_err = client.request("ping").unwrap_err();
        assert!(second_err.contains("invalidated"));
        let _ = srv.join();
    }

    #[test]
    fn test_os_file_lock_and_spawn_lock_guard_contention_and_release() {
        let base = private_state_dir().join(format!(
            "droiddom_lock_test_{}_{}.lock",
            std::process::id(),
            ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_file(&base);

        // 1. Acquire OS lock and verify contention reports metadata without unlinking lockfile
        let lock1 = OsFileLock::try_acquire(&base, "holder=worker1\n").unwrap();
        assert_eq!(lock1.path(), base.as_path());
        match OsFileLock::try_acquire(&base, "holder=worker2\n") {
            Err(OsFileLockError::Contended(meta)) => {
                assert!(
                    meta.contains("holder=worker1"),
                    "expected holder diagnostics, got {:?}",
                    meta
                );
            }
            Ok(_) => panic!("second OsFileLock::try_acquire must fail while lock1 is held"),
            Err(OsFileLockError::Io(e)) => panic!("unexpected IO error on contention: {}", e),
        }

        // SpawnLockGuard also respects the OS lock and never unlinks it on timeout
        let contend_err = SpawnLockGuard::acquire_at(base.clone(), "DEV_LOCK", 120)
            .err()
            .expect("contending SpawnLockGuard must time out");
        assert!(
            contend_err.contains("holder=worker1"),
            "err={}",
            contend_err
        );
        assert!(base.exists(), "timeout must never unlink active lockfile");

        // 2. Dropping lock1 releases the OS lock cleanly (without unlinking path)
        drop(lock1);
        let lock2 = OsFileLock::try_acquire(&base, "holder=worker2\n").unwrap();
        assert_eq!(fs::read_to_string(&base).unwrap(), "holder=worker2\n");
        drop(lock2);

        // 3. SpawnLockGuard acquires cleanly after release
        let guard = SpawnLockGuard::acquire_at(base.clone(), "DEV_LOCK", 200).unwrap();
        assert!(fs::read_to_string(&base).unwrap().contains("DEV_LOCK"));
        drop(guard);

        let _ = fs::remove_file(&base);
    }

    #[test]
    fn test_verify_ping_privilege_and_stop_shell_verification() {
        let root_ping: Value =
            serde_json::from_str(r#"{"ok":true,"pong":true,"serial":"ABC","uid":0}"#).unwrap();
        let shell_ping: Value =
            serde_json::from_str(r#"{"ok":true,"pong":true,"serial":"ABC","uid":2000}"#).unwrap();
        let no_uid_ping: Value =
            serde_json::from_str(r#"{"ok":true,"pong":true,"serial":"ABC"}"#).unwrap();

        assert_eq!(
            verify_ping_privilege(&root_ping, PrivilegeMode::Root, RootFlavor::SuDashC).unwrap(),
            Some(0)
        );
        assert!(
            verify_ping_privilege(&shell_ping, PrivilegeMode::Root, RootFlavor::SuDashC).is_err()
        );
        assert!(
            verify_ping_privilege(&no_uid_ping, PrivilegeMode::Root, RootFlavor::SuDashC).is_err()
        );

        assert_eq!(
            verify_ping_privilege(&shell_ping, PrivilegeMode::Shell, RootFlavor::UnrootedShell)
                .unwrap(),
            Some(2000)
        );
        assert!(
            verify_ping_privilege(&root_ping, PrivilegeMode::Shell, RootFlavor::UnrootedShell)
                .is_err()
        );
        assert!(
            verify_ping_privilege(
                &no_uid_ping,
                PrivilegeMode::Shell,
                RootFlavor::UnrootedShell
            )
            .is_err()
        );

        assert!(
            verify_ping_privilege(&root_ping, PrivilegeMode::Auto, RootFlavor::SuDashC).is_ok()
        );
        assert!(
            verify_ping_privilege(&shell_ping, PrivilegeMode::Auto, RootFlavor::SuDashC).is_err()
        );
        assert!(
            verify_ping_privilege(&shell_ping, PrivilegeMode::Auto, RootFlavor::UnrootedShell)
                .is_ok()
        );
        assert!(
            verify_ping_privilege(&root_ping, PrivilegeMode::Auto, RootFlavor::UnrootedShell)
                .is_err()
        );

        assert!(verify_stop_shell_output("DROIDDOM_STOPPED\n").is_ok());
        assert!(verify_stop_shell_output("DROIDDOM_STILL_RUNNING\n").is_err());
        assert!(verify_stop_shell_output("").is_err());
    }

    #[test]
    fn test_parse_adb_devices_l_output_variants() {
        let raw = "\
* daemon not running; starting now at tcp:5037\r\n\
* daemon started successfully\r\n\
List of devices attached\r\n\
R5CR123456A            device usb:1-2.3 product:q2qxxx model:SM_F926B device:q2q transport_id:1\r\n\
192.168.1.5:5555       device product:coral model:Pixel_4_XL device:coral transport_id:2\r\n\
[fe80::1]:5555         device product:panther model:Pixel_7 device:panther transport_id:3\r\n\
[2001:db8::dead:beef]:37245 device product:husky model:Pixel_8_Pro device:husky transport_id:4\r\n\
adb-R5CR123-abc._adb-tls-connect._tcp device product:oriole model:Pixel_6 device:oriole transport_id:5\r\n\
192.168.1.9:5555       offline transport_id:6\r\n\
R5CR999999B            unauthorized usb:1-3 transport_id:7\r\n\
emulator-5554          device model:sdk_gphone64 device:emu64xa transport_id:8\r\n\
R5CR777777C            no permissions (user in plugdev group) usb:1-4 transport_id:9\r\n\
\r\n";

        let devices = parse_adb_devices_l_output(raw);
        assert_eq!(devices.len(), 9);

        assert_eq!(
            devices[0],
            AdbDeviceInfo {
                serial: "R5CR123456A".into(),
                state: "device".into(),
                transport: "usb".into(),
                model: "SM_F926B".into(),
                product: "q2qxxx".into(),
                android_version: String::new(),
                hw_serial: String::new(),
            }
        );
        assert_eq!(devices[1].serial, "192.168.1.5:5555");
        assert_eq!(devices[1].state, "device");
        assert_eq!(devices[1].transport, "wifi");
        assert_eq!(devices[1].model, "Pixel_4_XL");
        assert_eq!(devices[1].product, "coral");

        assert_eq!(devices[2].serial, "[fe80::1]:5555");
        assert_eq!(devices[2].transport, "wifi");
        assert_eq!(devices[2].model, "Pixel_7");
        assert_eq!(devices[2].product, "panther");

        assert_eq!(devices[3].serial, "[2001:db8::dead:beef]:37245");
        assert_eq!(devices[3].transport, "wifi");
        assert_eq!(devices[3].model, "Pixel_8_Pro");
        assert_eq!(devices[3].product, "husky");

        assert_eq!(devices[4].serial, "adb-R5CR123-abc._adb-tls-connect._tcp");
        assert_eq!(devices[4].transport, "wifi");
        assert_eq!(devices[4].model, "Pixel_6");

        assert_eq!(devices[5].serial, "192.168.1.9:5555");
        assert_eq!(devices[5].state, "offline");
        assert_eq!(devices[5].transport, "wifi");
        assert!(devices[5].model.is_empty());
        assert!(devices[5].product.is_empty());

        assert_eq!(devices[6].serial, "R5CR999999B");
        assert_eq!(devices[6].state, "unauthorized");
        assert_eq!(devices[6].transport, "usb");
        assert!(devices[6].model.is_empty());

        assert_eq!(devices[7].serial, "emulator-5554");
        assert_eq!(devices[7].transport, "usb");
        assert_eq!(devices[7].model, "sdk_gphone64");
        assert_eq!(devices[7].product, "emu64xa");

        assert_eq!(devices[8].serial, "R5CR777777C");
        assert_eq!(devices[8].state, "no permissions");
        assert_eq!(devices[8].transport, "usb");
    }

    #[test]
    fn test_parse_device_meta_output_variants() {
        assert_eq!(
            parse_device_meta_output("14|R5CR123456A\n"),
            ("14".into(), "R5CR123456A".into())
        );
        assert_eq!(
            parse_device_meta_output("15|\r\n"),
            ("15".into(), String::new())
        );
        assert_eq!(
            parse_device_meta_output("|HW999"),
            (String::new(), "HW999".into())
        );
        assert_eq!(
            parse_device_meta_output("16\nR5CR_LINE2\n"),
            ("16".into(), "R5CR_LINE2".into())
        );
    }

    #[test]
    fn test_invalidate_device_caches_clears_memory_and_disk_state() {
        let pid = std::process::id();
        let target_serial = format!("TEST_HOTPLUG_TARGET_{}", pid);
        let keep_serial = format!("TEST_HOTPLUG_KEEP_{}", pid);

        let root_cache = ROOT_FLAVOR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let meta_cache = DEVICE_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        {
            let mut g = root_cache.lock().unwrap();
            g.insert(target_serial.clone(), RootFlavor::SuDashC);
            g.insert(keep_serial.clone(), RootFlavor::DirectAdbRoot);
        }
        {
            let mut g = meta_cache.lock().unwrap();
            let now = Instant::now();
            g.insert(
                target_serial.clone(),
                CachedDeviceMeta {
                    transport_id: "1".into(),
                    model: "Pixel".into(),
                    product: "panther".into(),
                    android_version: "15".into(),
                    hw_serial: "HW_TARGET".into(),
                    cached_at: now,
                },
            );
            g.insert(
                keep_serial.clone(),
                CachedDeviceMeta {
                    transport_id: "2".into(),
                    model: "Pixel".into(),
                    product: "husky".into(),
                    android_version: "14".into(),
                    hw_serial: "HW_KEEP".into(),
                    cached_at: now,
                },
            );
        }

        let target_fast = fastpath_cache_file(&target_serial);
        let target_tok = token_file_path(&target_serial);
        let keep_fast = fastpath_cache_file(&keep_serial);
        let keep_tok = token_file_path(&keep_serial);
        atomic_write_file(&target_fast, b"{}").unwrap();
        atomic_write_file(&target_tok, b"deadbeef000011112222333344445555").unwrap();
        atomic_write_file(&keep_fast, b"{}").unwrap();
        atomic_write_file(&keep_tok, b"cafebabe000011112222333344445555").unwrap();

        invalidate_device_caches(&target_serial);

        {
            let g = root_cache.lock().unwrap();
            assert!(!g.contains_key(&target_serial));
            assert_eq!(g.get(&keep_serial), Some(&RootFlavor::DirectAdbRoot));
        }
        {
            let g = meta_cache.lock().unwrap();
            assert!(!g.contains_key(&target_serial));
            let kept = g.get(&keep_serial).expect("keep_serial must remain cached");
            assert_eq!(kept.android_version, "14");
            assert_eq!(kept.hw_serial, "HW_KEEP");
        }
        assert!(!target_fast.exists());
        assert!(!target_tok.exists());
        assert!(keep_fast.exists());
        assert!(keep_tok.exists());

        // Cleanup sibling test fixtures
        clear_device_local_caches(&keep_serial);
        assert!(!keep_fast.exists());
        assert!(!keep_tok.exists());

        // Verify non-intrusive local port listening probe
        assert!(!is_local_port_listening(0));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bound_port = listener.local_addr().unwrap().port();
        assert!(is_local_port_listening(bound_port));
        drop(listener);
    }

    #[test]
    fn test_x_bug_p1_28_and_x_p2_01_resolve_serial_detailed_codes() {
        // Invalid explicit serial syntax -> INVALID_SERIAL
        let inv = resolve_serial_detailed(Some("-bad-serial")).unwrap_err();
        assert_eq!(inv.code, "INVALID_SERIAL");
        assert!(inv.candidates.is_empty());

        // Empty devices -> NO_ONLINE_DEVICE with `droiddom wifi pair` guidance (`X-P2-01`)
        let empty_err = resolve_from_device_entries_detailed(&[]).unwrap_err();
        assert_eq!(empty_err.code, "NO_ONLINE_DEVICE");
        assert!(empty_err.candidates.is_empty());
        assert!(
            empty_err.message.contains("droiddom wifi pair"),
            "msg={}",
            empty_err.message
        );
        assert!(
            empty_err.message.contains("droiddom wifi connect"),
            "msg={}",
            empty_err.message
        );

        // Multiple online devices -> MULTIPLE_DEVICES with candidate list
        let multi =
            parse_adb_devices_output("List of devices attached\nDEV_A\tdevice\nDEV_B\tdevice\n");
        let multi_err = resolve_from_device_entries_detailed(&multi).unwrap_err();
        assert_eq!(multi_err.code, "MULTIPLE_DEVICES");
        assert_eq!(multi_err.candidates, vec!["DEV_A", "DEV_B"]);

        // Unauthorized device -> DEVICE_UNAUTHORIZED
        let unauth = parse_adb_devices_output("List of devices attached\nR5CR001\tunauthorized\n");
        let unauth_err = resolve_from_device_entries_detailed(&unauth).unwrap_err();
        assert_eq!(unauth_err.code, "DEVICE_UNAUTHORIZED");
        assert_eq!(unauth_err.candidates, vec!["R5CR001"]);

        // Offline device -> DEVICE_OFFLINE
        let offline =
            parse_adb_devices_output("List of devices attached\n192.168.1.8:5555\toffline\n");
        let offline_err = resolve_from_device_entries_detailed(&offline).unwrap_err();
        assert_eq!(offline_err.code, "DEVICE_OFFLINE");
        assert_eq!(offline_err.candidates, vec!["192.168.1.8:5555"]);

        // Explicit serial lookup against entries -> DEVICE_NOT_FOUND with online candidates
        let single = parse_adb_devices_output("List of devices attached\nDEV_A\tdevice\n");
        let not_found = resolve_serial_against_entries(&single, Some("DEV_MISSING")).unwrap_err();
        assert_eq!(not_found.code, "DEVICE_NOT_FOUND");
        assert_eq!(not_found.candidates, vec!["DEV_A"]);
        assert_eq!(
            resolve_serial_against_entries(&single, Some("DEV_A")).unwrap(),
            "DEV_A"
        );
    }

    #[test]
    fn test_x_bug_p1_12_13_14_meta_cache_shared_token_and_port_scoped_invalidation() {
        // 1. DEVICE_META_CACHE validates (transport_id, model, product) and 15s wireless TTL (`X-BUG-P1-12`)
        let rows = parse_adb_devices_l_rows(
            "List of devices attached\n\
             192.168.1.50:5555 device product:husky model:Pixel_8_Pro transport_id:42\n",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].transport_id, "42");

        let now = Instant::now();
        let entry = CachedDeviceMeta {
            transport_id: "42".into(),
            model: "Pixel_8_Pro".into(),
            product: "husky".into(),
            android_version: "15".into(),
            hw_serial: "HW_PHONE_A".into(),
            cached_at: now,
        };
        assert!(is_device_meta_entry_valid(
            "192.168.1.50:5555",
            &entry,
            "42",
            "Pixel_8_Pro",
            "husky",
            now + Duration::from_secs(10),
        ));
        // Transport ID / model / product change invalidates immediately (DHCP reuse protection)
        assert!(!is_device_meta_entry_valid(
            "192.168.1.50:5555",
            &entry,
            "43",
            "Pixel_8_Pro",
            "husky",
            now + Duration::from_secs(1),
        ));
        assert!(!is_device_meta_entry_valid(
            "192.168.1.50:5555",
            &entry,
            "42",
            "Pixel_9",
            "husky",
            now + Duration::from_secs(1),
        ));
        // Wireless serial expires after 15s TTL; USB serial does not
        assert!(!is_device_meta_entry_valid(
            "192.168.1.50:5555",
            &entry,
            "42",
            "Pixel_8_Pro",
            "husky",
            now + Duration::from_secs(16),
        ));
        assert!(is_device_meta_entry_valid(
            "HW_PHONE_A",
            &entry,
            "42",
            "Pixel_8_Pro",
            "husky",
            now + Duration::from_secs(120),
        ));

        // 2. USB and Wi-Fi aliases of the same hw_serial share one daemon token (`X-BUG-P1-14`)
        let pid = std::process::id();
        let hw = format!("HW_SHARED_{}", pid);
        let wifi_alias = format!("192.0.2.{}:5555", (pid % 200) + 10);
        let shared_tok = "0123456789abcdef0123456789abcdef";
        record_probed_hw_serial_in_cache(&wifi_alias, Some("15"), &hw);
        persist_daemon_auth_token_for_device(&wifi_alias, Some(&hw), shared_tok).unwrap();
        assert_eq!(daemon_auth_token(&hw).as_deref(), Some(shared_tok));
        assert_eq!(daemon_auth_token(&wifi_alias).as_deref(), Some(shared_tok));
        assert!(token_file_path(&hw).exists());
        assert!(!token_file_path(&wifi_alias).exists());

        // 3. Port-scoped cache invalidation preserves newer session on a different port (`X-BUG-P1-13`)
        let port_serial = format!("TEST_PORT_SCOPE_{}", pid);
        let fast_entry = FastPathConnEntry {
            serial: port_serial.clone(),
            port: 41234,
            flavor: RootFlavor::UnrootedShell,
            mode_tag: mode_to_tag(PrivilegeMode::Auto),
            jar_len: EMBEDDED_AGENT_JAR.len(),
            jar_fp: agent_jar_fingerprint().to_string(),
            device_serialno: Some(port_serial.clone()),
            agent_version: Some("0.4".into()),
            daemon_uid: Some(2000),
        };
        atomic_write_file(
            &fastpath_cache_file(&port_serial),
            serde_json::to_string(&fast_entry).unwrap().as_bytes(),
        )
        .unwrap();
        atomic_write_file(&token_file_path(&port_serial), shared_tok.as_bytes()).unwrap();

        assert!(!clear_device_local_caches_if_port_matches(
            &port_serial,
            55555
        ));
        assert!(fastpath_cache_file(&port_serial).exists());
        assert!(token_file_path(&port_serial).exists());

        assert!(clear_device_local_caches_if_port_matches(
            &port_serial,
            41234
        ));
        assert!(!fastpath_cache_file(&port_serial).exists());
        assert!(!token_file_path(&port_serial).exists());

        // Cleanup shared token fixtures
        clear_device_local_caches(&wifi_alias);
        clear_device_local_caches(&hw);
    }

    #[test]
    fn test_build_daemon_launch_cmd_drops_direct_adb_root_to_shell_uid_2000() {
        let inner = "DROIDDOM_TOKEN=abc ANDROID_DATA=/data/local/tmp CLASSPATH=/data/local/tmp/droiddom-agent.jar nohup app_process / dev.droiddom.agent.Main >/data/local/tmp/droiddom-shell.log 2>&1 </dev/null &";

        // Stock unrooted or su-based device: `adb shell` is already uid=2000, so no su wrapper is added.
        assert_eq!(
            build_daemon_launch_cmd(RootFlavor::UnrootedShell, RootFlavor::UnrootedShell, inner),
            inner
        );
        assert_eq!(
            build_daemon_launch_cmd(RootFlavor::UnrootedShell, RootFlavor::SuDashC, inner),
            inner
        );

        // DirectAdbRoot device (`adbd` runs as uid=0): must explicitly drop to uid=2000 + u:r:shell:s0.
        let dropped =
            build_daemon_launch_cmd(RootFlavor::UnrootedShell, RootFlavor::DirectAdbRoot, inner);
        assert!(dropped.contains("-g 2000"));
        assert!(dropped.contains("-G 3003"));
        assert!(dropped.contains("-Z u:r:shell:s0"));
        assert!(dropped.contains("--ksu-no-new-privs"));
        assert!(dropped.contains("su 2000,1004,1007,1011,1015,1028,3003,3009 sh -c"));
        assert!(dropped.contains(inner));

        // Escapes embedded single quotes cleanly.
        let quoted = wrap_direct_root_shell_drop("echo 'hi'");
        assert!(quoted.contains("echo '\\''hi'\\''"));
    }
}
