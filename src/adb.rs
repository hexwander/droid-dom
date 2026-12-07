use crate::adb_ops::{apply_no_window, run_adb_raw_timeout, run_adb_timeout};
use serde_json::Value;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Write};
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
const SPAWN_LOCK_MAX_AGE_SECS: u64 = 120;
const SPAWN_LOCK_MALFORMED_GRACE_SECS: u64 = 2;

static AGENT_FINGERPRINT_CACHE: OnceLock<String> = OnceLock::new();
static ROOT_FLAVOR_CACHE: OnceLock<Mutex<HashMap<String, RootFlavor>>> = OnceLock::new();
static DEVICE_META_CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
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

fn sha256_prefix16_hex(data: &[u8]) -> String {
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
        "{:08x}{:08x}{:08x}{:08x}",
        state[0], state[1], state[2], state[3]
    )
}

/// Returns a deterministic 128-bit hex fingerprint of `EMBEDDED_AGENT_JAR`, computed once.
pub fn agent_jar_fingerprint() -> &'static str {
    AGENT_FINGERPRINT_CACHE
        .get_or_init(|| sha256_prefix16_hex(EMBEDDED_AGENT_JAR))
        .as_str()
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

fn token_file_path(serial: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "droiddom_tok_{}.txt",
        sanitize_serial_for_filename(serial)
    ))
}

fn persist_daemon_auth_token(serial: &str, token: &str) -> Result<(), String> {
    let path = token_file_path(serial);
    atomic_write_file(&path, token.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Returns the persisted per-serial daemon authentication token, if present.
pub fn daemon_auth_token(serial: &str) -> Option<String> {
    let raw = fs::read_to_string(token_file_path(serial)).ok()?;
    let tok = raw.trim();
    if tok.is_empty() || !tok.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(tok.to_string())
}

/// Writes `bytes` to a sibling temp file and atomically renames it over `path`.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating directory '{}': {}", parent.display(), e))?;
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("droiddom_tmp");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{}.tmp.{}.{}", base_name, std::process::id(), seq));

    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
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
            Ok(()) => return Ok(()),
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
}

fn mode_to_tag(mode: PrivilegeMode) -> u8 {
    match mode {
        PrivilegeMode::Auto => 0,
        PrivilegeMode::Root => 1,
        PrivilegeMode::Shell => 2,
    }
}

fn fastpath_cache_file(serial: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "droiddom_fastconn_{}.json",
        sanitize_serial_for_filename(serial)
    ))
}

fn legacy_default_fastpath_file() -> PathBuf {
    env::temp_dir().join("droiddom_fastconn_default.json")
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

    let entry = FastPathConnEntry {
        serial: serial.to_string(),
        port,
        flavor,
        mode_tag: mode_to_tag(mode),
        jar_len: EMBEDDED_AGENT_JAR.len(),
        jar_fp: agent_jar_fingerprint().to_string(),
        device_serialno,
        agent_version,
    };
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

#[cfg(target_os = "windows")]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    unsafe extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(h_process: *mut std::ffi::c_void, lp_exit_code: *mut u32) -> i32;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(target_os = "linux")]
fn is_pid_alive(pid: u32) -> bool {
    pid != 0 && Path::new(&format!("/proc/{}", pid)).exists()
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn is_pid_alive(pid: u32) -> bool {
    pid != 0
}

struct SpawnLockGuard {
    path: PathBuf,
    owner_tag: String,
}

fn parse_spawn_lock_content(raw: &str) -> Option<(u32, &str)> {
    let first_line = raw.lines().next()?.trim();
    let (pid_str, nonce) = first_line.split_once(':')?;
    let pid = pid_str.parse::<u32>().ok()?;
    if pid == 0 || nonce.is_empty() || !nonce.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some((pid, nonce))
}

fn lock_file_age_secs(path: &Path) -> Option<u64> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    SystemTime::now()
        .duration_since(modified)
        .ok()
        .map(|d| d.as_secs())
}

fn generate_lock_nonce() -> String {
    let rs = RandomState::new();
    let mut h = rs.build_hasher();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h.write_u128(nanos);
    h.write_u32(std::process::id());
    h.write_u64(ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed));
    format!("{:016x}", h.finish())
}

impl SpawnLockGuard {
    fn acquire(serial: &str) -> Result<Self, String> {
        let lock_path = env::temp_dir().join(format!(
            "droiddom_spawn_{}.lock",
            sanitize_serial_for_filename(serial)
        ));
        Self::acquire_at(
            lock_path,
            serial,
            SPAWN_LOCK_WAIT_MS,
            SPAWN_LOCK_MAX_AGE_SECS,
        )
    }

    fn acquire_at(
        lock_path: PathBuf,
        serial: &str,
        wait_ms: u64,
        max_age_secs: u64,
    ) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let my_pid = std::process::id();
        let owner_tag = format!("{}:{}", my_pid, generate_lock_nonce());

        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", owner_tag);
                    let _ = f.flush();
                    return Ok(Self {
                        path: lock_path,
                        owner_tag,
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Self::is_lock_reclaimable(&lock_path, max_age_secs) {
                        let _ = fs::remove_file(&lock_path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        // NEVER unlink an active owner's lockfile on timeout (`R2-P1-15`).
                        let holder = fs::read_to_string(&lock_path)
                            .ok()
                            .and_then(|raw| {
                                parse_spawn_lock_content(&raw)
                                    .map(|(pid, _)| format!(" (held by live PID {})", pid))
                            })
                            .unwrap_or_default();
                        return Err(format!(
                            "Timed out waiting for daemon spawn lock on {}{}",
                            serial, holder
                        ));
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    return Err(format!(
                        "Failed acquiring spawn lock '{}': {}",
                        lock_path.display(),
                        e
                    ));
                }
            }
        }
    }

    fn is_lock_reclaimable(path: &Path, max_age_secs: u64) -> bool {
        let age_secs = lock_file_age_secs(path).unwrap_or(0);
        if age_secs > max_age_secs {
            return true;
        }
        match fs::read_to_string(path) {
            Ok(raw) => match parse_spawn_lock_content(&raw) {
                Some((pid, _)) => !is_pid_alive(pid),
                None => age_secs >= SPAWN_LOCK_MALFORMED_GRACE_SECS,
            },
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => age_secs > max_age_secs,
        }
    }
}

impl Drop for SpawnLockGuard {
    fn drop(&mut self) {
        // Only remove the lockfile if it still belongs to our exact `{pid}:{nonce}` (`R2-P1-15`).
        if let Ok(raw) = fs::read_to_string(&self.path)
            && raw.trim() == self.owner_tag
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl DaemonClient {
    pub fn connect_or_spawn(serial_opt: Option<&str>, mode: PrivilegeMode) -> Result<Self, String> {
        // Resolve exact serial first (NEVER reuse a global cross-device default cache!)
        let serial = resolve_serial(serial_opt)?;

        // 0. Per-serial ultra-fast zero-ADB-spawn warm TCP path (<0.5ms connect, verified by token + fingerprint + ping serial!)
        if let Ok(raw) = fs::read_to_string(fastpath_cache_file(&serial))
            && let Ok(cached) = serde_json::from_str::<FastPathConnEntry>(&raw)
            && cached.serial == serial
            && cached.jar_fp == agent_jar_fingerprint()
            && cached.jar_len == EMBEDDED_AGENT_JAR.len()
            && cached.mode_tag == mode_to_tag(mode)
            && let Ok(mut client) =
                Self::try_dial_with_timeout(&cached.serial, cached.port, cached.flavor, 90)
            && let Ok(ping_val) = client.ping_value()
            && verify_ping_identity(
                &serial,
                &ping_val,
                cached.device_serialno.as_deref(),
                cached.agent_version.as_deref(),
            )
            .is_ok()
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

        // 1. Reuse warm daemon if already alive AND matches our embedded agent jar fingerprint
        if remote_jar_matches_embedded(&serial)
            && let Some(existing_port) = find_existing_forward_port(&serial)
            && let Ok(mut client) = Self::try_dial(&serial, existing_port, target_flavor)
            && let Ok(ping_val) = client.ping_value()
            && verify_ping_identity(&serial, &ping_val, None, None).is_ok()
        {
            save_fastpath_entry(&serial, existing_port, target_flavor, mode, &ping_val);
            return Ok(client);
        }

        // 2. Serialize cold push + spawn per serial so concurrent callers never `pkill` each other
        let _spawn_lock = SpawnLockGuard::acquire(&serial)?;

        // Re-check warm daemon after acquiring spawn lock (another caller may have just spawned it)
        if remote_jar_matches_embedded(&serial)
            && let Some(existing_port) = find_existing_forward_port(&serial)
            && let Ok(mut client) = Self::try_dial(&serial, existing_port, target_flavor)
            && let Ok(ping_val) = client.ping_value()
            && verify_ping_identity(&serial, &ping_val, None, None).is_ok()
        {
            save_fastpath_entry(&serial, existing_port, target_flavor, mode, &ping_val);
            return Ok(client);
        }

        // 3. Push embedded jar + fingerprint marker
        push_embedded_jar(&serial)?;

        // 4. Generate fresh 32-hex auth token, persist per-serial, and spawn detached resident daemon
        let auth_token = generate_daemon_token();
        persist_daemon_auth_token(&serial, &auth_token)?;
        spawn_remote_daemon(&serial, target_flavor, &auth_token)?;

        // 5. Prune stale forwards and bind fresh dynamic host TCP port -> device:27918
        let port = setup_adb_forward(&serial)?;

        // 6. Poll socket readiness up to 3.5s
        let deadline = Instant::now() + Duration::from_millis(3500);
        let mut last_err = String::from("Daemon socket not ready");
        while Instant::now() < deadline {
            match Self::try_dial(&serial, port, target_flavor) {
                Ok(mut client) => match client.ping_value() {
                    Ok(ping_val) => match verify_ping_identity(&serial, &ping_val, None, None) {
                        Ok(()) => {
                            save_fastpath_entry(&serial, port, target_flavor, mode, &ping_val);
                            return Ok(client);
                        }
                        Err(e) => last_err = e,
                    },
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
        Self::try_dial_with_timeout(serial, port, flavor, 400)
    }

    fn try_dial_with_timeout(
        serial: &str,
        port: u16,
        flavor: RootFlavor,
        connect_timeout_ms: u64,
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
        if let Some(tok) = daemon_auth_token(serial) {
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

fn parse_adb_devices_l_output(stdout: &str) -> Vec<AdbDeviceInfo> {
    let mut devices = Vec::new();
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
        for &tok in &tokens[meta_start..] {
            if let Some(val) = tok.strip_prefix("model:") {
                model = val.to_string();
            } else if let Some(val) = tok.strip_prefix("product:") {
                product = val.to_string();
            } else if let Some(val) = tok.strip_prefix("device:") {
                device_codename = val.to_string();
            }
        }
        if product.is_empty() && !device_codename.is_empty() {
            product = device_codename;
        }

        devices.push(AdbDeviceInfo {
            serial: serial.to_string(),
            state,
            transport: infer_transport(serial).to_string(),
            model,
            product,
            android_version: String::new(),
            hw_serial: String::new(),
        });
    }
    devices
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

fn fetch_device_meta(serial: &str) -> Option<(String, String)> {
    const META_CMD: &str = r#"v="$(getprop ro.build.version.release)"; s="$(getprop ro.serialno)"; if [ -z "$s" ] || [ "$s" = "unknown" ]; then s="$(getprop ro.boot.serialno)"; fi; printf '%s|%s\n' "$v" "$s""#;
    let out = run_adb_timeout(&["-s", serial, "shell", META_CMD], 2500).ok()?;
    let (ver, hw) = parse_device_meta_output(&out);
    if ver.is_empty() && hw.is_empty() {
        None
    } else {
        Some((ver, hw))
    }
}

/// Lists all attached ADB devices (`adb devices -l`) with transport/model/product metadata.
/// When `enrich_online` is true, populates cached `android_version` (`ro.build.version.release`)
/// and `hw_serial` (`ro.serialno`) for online devices (`state == "device"`).
pub fn list_adb_devices_detailed(enrich_online: bool) -> Result<Vec<AdbDeviceInfo>, String> {
    let stdout = run_adb_timeout(&["devices", "-l"], 4000)?;
    let mut devices = parse_adb_devices_l_output(&stdout);

    let online_serials: HashSet<&str> = devices
        .iter()
        .filter(|d| d.state == "device")
        .map(|d| d.serial.as_str())
        .collect();

    if let Some(cache) = DEVICE_META_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        guard.retain(|k, _| online_serials.contains(k.as_str()));
    }

    if enrich_online {
        let cache = DEVICE_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        for dev in &mut devices {
            if dev.state != "device" {
                continue;
            }
            let cached = cache
                .lock()
                .ok()
                .and_then(|guard| guard.get(&dev.serial).cloned());
            if let Some((ver, hw)) = cached {
                dev.android_version = ver;
                dev.hw_serial = hw;
            } else if let Some((ver, hw)) = fetch_device_meta(&dev.serial) {
                if let Ok(mut guard) = cache.lock() {
                    guard.insert(dev.serial.clone(), (ver.clone(), hw.clone()));
                }
                dev.android_version = ver;
                dev.hw_serial = hw;
            }
        }
    }

    Ok(devices)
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
        "No online ADB devices found (`adb devices`). Connect an Android device with USB debugging enabled or run `droiddom wifi connect <ip:port>`.".into()
    } else {
        format!("No online ADB devices available — {}.", hints.join("; "))
    }
}

fn resolve_from_device_entries(entries: &[AdbDeviceEntry]) -> Result<String, String> {
    let online: Vec<&str> = entries
        .iter()
        .filter(|e| e.state == "device")
        .map(|e| e.serial.as_str())
        .collect();

    match online.len() {
        0 => Err(format_no_online_devices_error(entries)),
        1 => {
            validate_serial(online[0])?;
            Ok(online[0].to_string())
        }
        _ => Err(format!(
            "Multiple online ADB devices found: [{}]. Specify a target with CLI `-s <serial>`, MCP `serial` parameter, or `DROIDDOM_SERIAL=<serial>`.",
            online.join(", ")
        )),
    }
}

fn list_adb_device_entries() -> Result<Vec<AdbDeviceEntry>, String> {
    let raw = run_adb_raw_timeout(&["devices"], 5000)?;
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

pub fn resolve_serial(serial_opt: Option<&str>) -> Result<String, String> {
    if let Some(s) = serial_opt
        && !s.trim().is_empty()
    {
        let trimmed = s.trim();
        validate_serial(trimmed)?;
        return Ok(trimmed.to_string());
    }
    if let Ok(env_s) = env::var("DROIDDOM_SERIAL")
        && !env_s.trim().is_empty()
    {
        let trimmed = env_s.trim();
        validate_serial(trimmed)?;
        return Ok(trimmed.to_string());
    }
    let entries = list_adb_device_entries()?;
    resolve_from_device_entries(&entries)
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

fn push_embedded_jar(serial: &str) -> Result<(), String> {
    let safe_serial = sanitize_serial_for_filename(serial);
    let fp = agent_jar_fingerprint();
    let tmp_path: PathBuf = env::temp_dir().join(format!(
        "droiddom-agent-{}-{}-{}.jar",
        fp,
        safe_serial,
        std::process::id()
    ));
    atomic_write_file(&tmp_path, EMBEDDED_AGENT_JAR)?;

    let tmp_str = tmp_path
        .to_str()
        .ok_or_else(|| "Temp agent jar path is not valid UTF-8".to_string())?;
    let push_res = run_adb_timeout(&["-s", serial, "push", tmp_str, REMOTE_JAR_PATH], 20_000);
    let _ = fs::remove_file(&tmp_path);
    push_res.map_err(|e| format!("adb push failed: {}", e))?;

    let write_fp_cmd = format!("printf '%s' '{}' > {}", fp, REMOTE_FP_PATH);
    let _ = run_adb_timeout(&["-s", serial, "shell", &write_fp_cmd], 4000);
    Ok(())
}

fn spawn_remote_daemon(serial: &str, flavor: RootFlavor, auth_token: &str) -> Result<(), String> {
    // Always use highest available privilege to clean up any prior daemon (e.g. switching root -> shell)
    let cleanup_flavor = probe_root_flavor(serial);
    let kill_inner = "pkill -f dev.droiddom.agent.Main >/dev/null 2>&1 || true";
    let _ = run_adb_timeout(
        &[
            "-s",
            serial,
            "shell",
            &cleanup_flavor.wrap_shell_cmd(kill_inner),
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

    let wrapped = flavor.wrap_shell_cmd(&inner_start);
    let mut cmd = Command::new("adb");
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

pub fn stop_daemon(serial_opt: Option<&str>) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let flavor = probe_root_flavor(&serial);
    if let Some(port) = find_existing_forward_port(&serial)
        && let Ok(mut client) = DaemonClient::try_dial(&serial, port, flavor)
    {
        let _ = client.request_with_timeout("quit", 1500);
    }
    prune_forwards_for_target(&serial, DEVICE_TCP_TARGET);
    prune_forwards_for_target(&serial, DEVICE_VIDEO_TCP_TARGET);

    let kill_cmd =
        flavor.wrap_shell_cmd("pkill -f dev.droiddom.agent.Main >/dev/null 2>&1 || true");
    let _ = run_adb_timeout(&["-s", &serial, "shell", &kill_cmd], 4000);
    clear_device_local_caches(&serial);
    let _ = fs::remove_file(legacy_default_fastpath_file());
    Ok(serial)
}

#[allow(dead_code)]
pub fn state_cache_path(serial: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "droiddom_refs_{}.json",
        sanitize_serial_for_filename(serial)
    ))
}

pub fn state_cache_path_for_scope(serial: &str, scope: &str) -> PathBuf {
    let safe_serial = sanitize_serial_for_filename(serial);
    let safe_scope = sanitize_serial_for_filename(scope);
    env::temp_dir().join(format!("droiddom_refs_{}_{}.json", safe_serial, safe_scope))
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
            sha256_prefix16_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223"
        );
        let fp = agent_jar_fingerprint();
        assert_eq!(fp.len(), 32);
        assert!(fp.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(fp, agent_jar_fingerprint());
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
    fn test_spawn_lock_guard_live_pid_and_nonce_safety() {
        let base = env::temp_dir().join(format!(
            "droiddom_lock_test_{}_{}.lock",
            std::process::id(),
            generate_lock_nonce()
        ));
        let _ = fs::remove_file(&base);

        // 1. Live owner lock must NOT be unlinked on timeout (`R2-P1-15`)
        let live_guard = SpawnLockGuard::acquire_at(base.clone(), "DEV_LOCK", 200, 120).unwrap();
        let orig_content = fs::read_to_string(&base).unwrap();
        let (pid, nonce) = parse_spawn_lock_content(&orig_content).unwrap();
        assert_eq!(pid, std::process::id());
        assert!(!nonce.is_empty());

        let contend_err = SpawnLockGuard::acquire_at(base.clone(), "DEV_LOCK", 120, 120)
            .err()
            .expect("contending lock against live PID must fail");
        assert!(contend_err.contains("live PID"), "err={}", contend_err);
        assert_eq!(
            fs::read_to_string(&base).unwrap(),
            orig_content,
            "timeout must never unlink live owner's lockfile"
        );

        // 2. Drop removes lockfile when `{pid}:{nonce}` still matches
        drop(live_guard);
        assert!(!base.exists());

        // 3. Dead PID lockfile IS reclaimed cleanly
        let dead_pid: u32 = 999_999_999;
        assert!(!is_pid_alive(dead_pid));
        fs::write(&base, format!("{}:deadnonce1234\n", dead_pid)).unwrap();
        let reclaimed = SpawnLockGuard::acquire_at(base.clone(), "DEV_LOCK", 250, 120).unwrap();
        let new_content = fs::read_to_string(&base).unwrap();
        assert_eq!(new_content.trim(), reclaimed.owner_tag);

        // 4. Drop MUST NOT unlink another owner's newly written `{pid}:{nonce}`
        let foreign_tag = format!("{}:foreignnonce9999\n", std::process::id());
        fs::write(&base, &foreign_tag).unwrap();
        drop(reclaimed);
        assert_eq!(
            fs::read_to_string(&base).unwrap(),
            foreign_tag,
            "Drop must never delete a lockfile owned by a different nonce"
        );

        let _ = fs::remove_file(&base);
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
            g.insert(target_serial.clone(), ("15".into(), "HW_TARGET".into()));
            g.insert(keep_serial.clone(), ("14".into(), "HW_KEEP".into()));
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
            assert_eq!(
                g.get(&keep_serial),
                Some(&("14".to_string(), "HW_KEEP".to_string()))
            );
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
}
