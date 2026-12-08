use crate::adb::{
    DaemonClient, OsFileLock, OsFileLockError, PrivilegeMode, atomic_write_file, check_agent_ok,
    list_online_serials, private_state_dir, resolve_serial, sanitize_serial_for_filename,
    sha256_hex, validate_serial,
};
use serde_json::Value;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const B64_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const DEFAULT_ADB_PIPE_LIMIT_BYTES: usize = 4 * 1024 * 1024;
const SCREENCAP_PIPE_LIMIT_BYTES: usize = 16 * 1024 * 1024;
const HANDOFF_NOTIFICATION_TAG: &str = "droiddom_handoff";
const INVALID_ADB_OVERRIDE_PREFIX: &str = "[INVALID_ADB_OVERRIDE]";
const MAX_MANAGED_ADB_ZIP_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_ZIP_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const SETUP_ADB_LOCK_WAIT_MS: u64 = 60_000;

#[cfg(target_os = "windows")]
const ADB_EXE_NAME: &str = "adb.exe";
#[cfg(not(target_os = "windows"))]
const ADB_EXE_NAME: &str = "adb";

const OFFICIAL_ADB_ZIP_WINDOWS: &str =
    "https://dl.google.com/android/repository/platform-tools-latest-windows.zip";
const OFFICIAL_ADB_ZIP_MACOS: &str =
    "https://dl.google.com/android/repository/platform-tools-latest-darwin.zip";
const OFFICIAL_ADB_ZIP_LINUX: &str =
    "https://dl.google.com/android/repository/platform-tools-latest-linux.zip";

static ADB_RESOLUTION_CACHE: OnceLock<Mutex<Option<AdbResolution>>> = OnceLock::new();
static ADB_SERVER_WARM_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static MANAGED_STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Returns `true` when an ADB resolution error originated from an explicit invalid `DROIDDOM_ADB` override.
pub fn is_invalid_adb_override_err(err: &str) -> bool {
    err.contains(INVALID_ADB_OVERRIDE_PREFIX)
}

/// Resolved ADB binary path and discovery tier (`env` | `path` | `sdk_scan` | `bundled_sibling` | `cached_download`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AdbResolution {
    pub path: PathBuf,
    pub source: String,
}

#[derive(Debug, Clone)]
struct AdbSearchContext {
    is_windows: bool,
    cwd: Option<PathBuf>,
    env_adb: Option<String>,
    path_dirs: Vec<PathBuf>,
    sdk_candidates: Vec<PathBuf>,
    exe_dir: Option<PathBuf>,
    managed_dir: PathBuf,
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, String> {
        let staging_parent = private_state_dir().join("staging");
        Self::create_in(&staging_parent, prefix)
    }

    fn create_in(parent: &Path, prefix: &str) -> Result<Self, String> {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed creating staging parent directory '{}': {}",
                parent.display(),
                e
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for _ in 0..16 {
            let seq = MANAGED_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("{}_{}_{}_{}", prefix, pid, nanos, seq));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
                    }
                    return Ok(Self { path: dir });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "Failed creating staging directory '{}': {}",
                        dir.display(),
                        e
                    ));
                }
            }
        }
        Err("Failed creating unique staging directory after retries".into())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn normalize_env_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .map(str::trim)
        .unwrap_or(trimmed)
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|s| normalize_env_path(&s).to_string())
        .filter(|s| !s.is_empty())
}

fn paths_refer_to_same_entry(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    #[cfg(target_os = "windows")]
    {
        let na = a
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        let nb = b
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        !na.is_empty() && na == nb
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let raw = path.to_string_lossy();
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{}", unc));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn lexical_clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn absolutize_path(path: &Path, cwd: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return lexical_clean_path(path);
    }
    let joined = if let Some(base) = cwd {
        base.join(path)
    } else if let Ok(cur) = env::current_dir() {
        cur.join(path)
    } else {
        path.to_path_buf()
    };
    if let Ok(canon) = fs::canonicalize(&joined) {
        strip_windows_verbatim_prefix(canon)
    } else {
        lexical_clean_path(&joined)
    }
}

fn is_valid_adb_file_for_os(path: &Path, is_windows: bool) -> bool {
    if !path.is_file() {
        return false;
    }
    if is_windows {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).is_ok_and(|m| (m.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn has_windows_adb_sibling_dlls(adb_path: &Path) -> bool {
    let check_dir = |p: &Path| {
        p.parent().is_some_and(|dir| {
            dir.join("AdbWinApi.dll").is_file() && dir.join("AdbWinUsbApi.dll").is_file()
        })
    };
    if check_dir(adb_path) {
        return true;
    }
    fs::canonicalize(adb_path).is_ok_and(|canon| check_dir(&canon))
}

fn is_windows_scoop_shim(adb_path: &Path) -> bool {
    adb_path
        .parent()
        .is_some_and(|parent| parent.join("adb.shim").is_file())
}

fn is_valid_adb_candidate(path: &Path, is_windows: bool, require_windows_dlls: bool) -> bool {
    if !is_valid_adb_file_for_os(path, is_windows) {
        return false;
    }
    if !is_windows {
        return true;
    }
    if require_windows_dlls {
        has_windows_adb_sibling_dlls(path)
    } else {
        has_windows_adb_sibling_dlls(path) || is_windows_scoop_shim(path)
    }
}

fn invalid_adb_override_error(is_windows: bool, detail: &str) -> String {
    let fix_hint = if is_windows {
        "Fix with `$env:DROIDDOM_ADB = 'C:\\path\\to\\adb.exe'` or unset it (PowerShell: `Remove-Item Env:DROIDDOM_ADB`; cmd.exe: `set DROIDDOM_ADB=`)."
    } else {
        "Fix with `export DROIDDOM_ADB=/path/to/adb` or unset it (`unset DROIDDOM_ADB`)."
    };
    format!("{} {} {}", INVALID_ADB_OVERRIDE_PREFIX, detail, fix_hint)
}

fn validate_env_adb_path_with_probe<F>(
    raw: &str,
    is_windows: bool,
    cwd: Option<&Path>,
    probe: Option<&F>,
) -> Result<PathBuf, String>
where
    F: Fn(&Path) -> Result<String, String>,
{
    let trimmed = normalize_env_path(raw);
    let path = absolutize_path(Path::new(trimmed), cwd);
    if !path.is_file() {
        return Err(invalid_adb_override_error(
            is_windows,
            &format!(
                "DROIDDOM_ADB is set to '{}' (resolved to '{}'), which does not exist or is not a file.",
                trimmed,
                path.display()
            ),
        ));
    }
    if is_windows {
        let parent_is_platform_tools = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("platform-tools"));
        if parent_is_platform_tools && !has_windows_adb_sibling_dlls(&path) {
            return Err(invalid_adb_override_error(
                true,
                &format!(
                    "DROIDDOM_ADB points to '{}', but required Windows DLLs (AdbWinApi.dll, AdbWinUsbApi.dll) are missing from its directory.",
                    path.display()
                ),
            ));
        }
        let has_valid_ext = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "exe" | "cmd" | "bat" | "com"
                )
            });
        if !has_windows_adb_sibling_dlls(&path) && !has_valid_ext {
            return Err(invalid_adb_override_error(
                true,
                &format!(
                    "DROIDDOM_ADB points to '{}', which is not a valid Windows executable (.exe/.cmd/.bat) and lacks sibling ADB DLLs.",
                    path.display()
                ),
            ));
        }
    } else if !is_valid_adb_file_for_os(&path, false) {
        return Err(invalid_adb_override_error(
            false,
            &format!(
                "DROIDDOM_ADB points to '{}', which is not executable (run `chmod +x '{}'`).",
                path.display(),
                path.display()
            ),
        ));
    }
    if let Some(probe_fn) = probe {
        probe_fn(&path).map_err(|e| {
            invalid_adb_override_error(
                is_windows,
                &format!(
                    "DROIDDOM_ADB points to '{}', which failed `adb --version` verification ({}).",
                    path.display(),
                    e
                ),
            )
        })?;
    }
    Ok(path)
}

enum CandidateCheck {
    Absent,
    Valid(PathBuf),
    Broken(String),
}

fn evaluate_implicit_candidate<F>(
    raw_candidate: &Path,
    tier: &str,
    is_windows: bool,
    require_windows_dlls: bool,
    cwd: Option<&Path>,
    probe: Option<&F>,
) -> CandidateCheck
where
    F: Fn(&Path) -> Result<String, String>,
{
    let candidate = absolutize_path(raw_candidate, cwd);
    if !candidate.is_file() {
        return CandidateCheck::Absent;
    }
    if !is_valid_adb_file_for_os(&candidate, is_windows) {
        return CandidateCheck::Broken(format!(
            "[{}] skipped '{}': file is not executable",
            tier,
            candidate.display()
        ));
    }
    if is_windows {
        let has_dlls = has_windows_adb_sibling_dlls(&candidate);
        if require_windows_dlls && !has_dlls {
            return CandidateCheck::Broken(format!(
                "[{}] skipped '{}': missing required Windows DLLs (AdbWinApi.dll, AdbWinUsbApi.dll)",
                tier,
                candidate.display()
            ));
        }
        if !require_windows_dlls
            && !has_dlls
            && probe.is_none()
            && !is_windows_scoop_shim(&candidate)
        {
            return CandidateCheck::Broken(format!(
                "[{}] skipped '{}': missing sibling ADB DLLs (AdbWinApi.dll, AdbWinUsbApi.dll) and no adb.shim marker",
                tier,
                candidate.display()
            ));
        }
    }
    if let Some(probe_fn) = probe
        && let Err(e) = probe_fn(&candidate)
    {
        return CandidateCheck::Broken(format!(
            "[{}] skipped '{}': `adb --version` probe failed ({})",
            tier,
            candidate.display(),
            e
        ));
    }
    CandidateCheck::Valid(candidate)
}

fn read_managed_current_version_dir(managed_dir: &Path) -> Option<PathBuf> {
    let pointer = managed_dir.join("current.txt");
    let raw = fs::read_to_string(pointer).ok()?;
    let ver = raw.trim();
    if ver.is_empty()
        || ver == "."
        || ver == ".."
        || ver.contains('/')
        || ver.contains('\\')
        || ver.contains(':')
        || !ver
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(managed_dir.join("versions").join(ver))
}

fn managed_adb_candidates(managed_dir: &Path, adb_name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(ver_dir) = read_managed_current_version_dir(managed_dir) {
        out.push(ver_dir.join(adb_name));
    }
    out.push(managed_dir.join(adb_name));
    out
}

fn missing_adb_error_message() -> String {
    "ADB binary not found in DROIDDOM_ADB, PATH, standard Android SDK locations, bundled directory, or managed cache. \
Run `droiddom setup-adb` (or `droiddom doctor --fix`) to auto-download Android Platform-Tools, \
install Android Platform-Tools manually, or set `DROIDDOM_ADB=/path/to/adb`."
        .to_string()
}

fn collect_sdk_scan_candidates(
    os: &str,
    android_home: Option<&Path>,
    android_sdk_root: Option<&Path>,
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let adb_name = if os == "windows" { "adb.exe" } else { "adb" };
    let mut candidates = Vec::new();

    if let Some(sdk) = android_home {
        candidates.push(sdk.join("platform-tools").join(adb_name));
    }
    if let Some(sdk) = android_sdk_root {
        candidates.push(sdk.join("platform-tools").join(adb_name));
    }

    match os {
        "windows" => {
            if let Some(lad) = local_app_data {
                candidates.push(
                    lad.join("Android")
                        .join("Sdk")
                        .join("platform-tools")
                        .join("adb.exe"),
                );
            }
            candidates.push(PathBuf::from(r"C:\Program Files\platform-tools\adb.exe"));
            candidates.push(PathBuf::from(r"C:\Android\platform-tools\adb.exe"));
            if let Some(profile) = user_profile {
                candidates.push(profile.join("scoop").join("shims").join("adb.exe"));
                candidates.push(
                    profile
                        .join("scoop")
                        .join("apps")
                        .join("adb")
                        .join("current")
                        .join("adb.exe"),
                );
            }
            candidates.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin\adb.exe"));
        }
        "macos" => {
            if let Some(h) = home {
                candidates.push(
                    h.join("Library")
                        .join("Android")
                        .join("sdk")
                        .join("platform-tools")
                        .join("adb"),
                );
            }
            candidates.push(PathBuf::from("/opt/homebrew/bin/adb"));
            candidates.push(PathBuf::from("/usr/local/bin/adb"));
        }
        _ => {
            if let Some(h) = home {
                candidates.push(
                    h.join("Android")
                        .join("Sdk")
                        .join("platform-tools")
                        .join("adb"),
                );
            }
            candidates.push(PathBuf::from("/usr/bin/adb"));
            candidates.push(PathBuf::from("/usr/local/bin/adb"));
        }
    }

    candidates
}

fn is_dir_under_managed(dir: &Path, managed_dir: &Path) -> bool {
    if paths_refer_to_same_entry(dir, managed_dir) {
        return true;
    }
    if let (Ok(cd), Ok(cm)) = (fs::canonicalize(dir), fs::canonicalize(managed_dir)) {
        return cd.starts_with(&cm);
    }
    dir.starts_with(managed_dir)
}

fn resolve_adb_with_context_and_probe<F>(
    ctx: &AdbSearchContext,
    probe: Option<&F>,
) -> Result<(AdbResolution, Vec<String>), String>
where
    F: Fn(&Path) -> Result<String, String>,
{
    let adb_name = if ctx.is_windows { "adb.exe" } else { "adb" };
    let cwd = ctx.cwd.as_deref();
    let mut diagnostics = Vec::new();

    // Tier 1: Explicit DROIDDOM_ADB override (never silently fall through if set & invalid)
    if let Some(raw_env) = ctx
        .env_adb
        .as_deref()
        .map(normalize_env_path)
        .filter(|s| !s.is_empty())
    {
        let path = validate_env_adb_path_with_probe(raw_env, ctx.is_windows, cwd, probe)?;
        return Ok((
            AdbResolution {
                path,
                source: "env".to_string(),
            },
            diagnostics,
        ));
    }

    let abs_exe_dir = ctx.exe_dir.as_deref().map(|d| absolutize_path(d, cwd));
    let exe_platform_tools = abs_exe_dir.as_ref().map(|d| d.join("platform-tools"));
    let abs_managed_dir = absolutize_path(&ctx.managed_dir, cwd);
    let is_bundled_dir = |dir: &Path| {
        abs_exe_dir
            .as_deref()
            .is_some_and(|ed| paths_refer_to_same_entry(dir, ed))
            || exe_platform_tools
                .as_deref()
                .is_some_and(|pt| paths_refer_to_same_entry(dir, pt))
    };

    // Tier 2a: System PATH (defer our own bundled exe_dir & managed cache dir so existing
    // system / Android Studio ADB servers always take priority and never get killed by mismatch)
    for raw_dir in &ctx.path_dirs {
        if raw_dir.as_os_str().is_empty() {
            continue;
        }
        let dir = absolutize_path(raw_dir, cwd);
        if is_bundled_dir(&dir) || is_dir_under_managed(&dir, &abs_managed_dir) {
            continue;
        }
        let candidate = dir.join(adb_name);
        match evaluate_implicit_candidate(&candidate, "path", ctx.is_windows, false, cwd, probe) {
            CandidateCheck::Valid(path) => {
                return Ok((
                    AdbResolution {
                        path,
                        source: "path".to_string(),
                    },
                    diagnostics,
                ));
            }
            CandidateCheck::Broken(msg) => diagnostics.push(msg),
            CandidateCheck::Absent => {}
        }
    }

    // Tier 2b: Standard OS Android SDK / package-manager locations (even when not in PATH)
    for candidate in &ctx.sdk_candidates {
        match evaluate_implicit_candidate(candidate, "sdk_scan", ctx.is_windows, false, cwd, probe)
        {
            CandidateCheck::Valid(path) => {
                return Ok((
                    AdbResolution {
                        path,
                        source: "sdk_scan".to_string(),
                    },
                    diagnostics,
                ));
            }
            CandidateCheck::Broken(msg) => diagnostics.push(msg),
            CandidateCheck::Absent => {}
        }
    }

    // Tier 3: Bundled ADB next to the droiddom executable (<exe_dir>/adb or <exe_dir>/platform-tools/adb)
    if let Some(exe_dir) = abs_exe_dir.as_deref() {
        for candidate in [
            exe_dir.join(adb_name),
            exe_dir.join("platform-tools").join(adb_name),
        ] {
            match evaluate_implicit_candidate(
                &candidate,
                "bundled_sibling",
                ctx.is_windows,
                true,
                cwd,
                probe,
            ) {
                CandidateCheck::Valid(path) => {
                    return Ok((
                        AdbResolution {
                            path,
                            source: "bundled_sibling".to_string(),
                        },
                        diagnostics,
                    ));
                }
                CandidateCheck::Broken(msg) => diagnostics.push(msg),
                CandidateCheck::Absent => {}
            }
        }
    }

    // Tier 4: DroidDOM managed auto-downloaded cache (versioned current.txt pointer -> legacy direct layout)
    for candidate in managed_adb_candidates(&abs_managed_dir, adb_name) {
        match evaluate_implicit_candidate(
            &candidate,
            "cached_download",
            ctx.is_windows,
            true,
            cwd,
            probe,
        ) {
            CandidateCheck::Valid(path) => {
                return Ok((
                    AdbResolution {
                        path,
                        source: "cached_download".to_string(),
                    },
                    diagnostics,
                ));
            }
            CandidateCheck::Broken(msg) => diagnostics.push(msg),
            CandidateCheck::Absent => {}
        }
    }

    let mut err = missing_adb_error_message();
    if !diagnostics.is_empty() {
        err.push_str(&format!(
            " Skipped broken candidate(s): {}",
            diagnostics.join("; ")
        ));
    }
    Err(err)
}

#[cfg(test)]
type AdbProbeFn = fn(&Path) -> Result<String, String>;

#[cfg(test)]
fn resolve_adb_with_context(ctx: &AdbSearchContext) -> Result<AdbResolution, String> {
    let no_probe: Option<&AdbProbeFn> = None;
    resolve_adb_with_context_and_probe(ctx, no_probe).map(|(res, _)| res)
}

/// Returns the DroidDOM-managed directory where `setup-adb` / `doctor --fix` stores downloaded Platform-Tools.
pub fn managed_adb_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(local_app_data) = env_non_empty("LOCALAPPDATA") {
            return PathBuf::from(local_app_data)
                .join("droiddom")
                .join("platform-tools");
        }
        env::temp_dir().join("droiddom").join("platform-tools")
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(home) = env_non_empty("HOME") {
            return PathBuf::from(home).join(".droiddom").join("platform-tools");
        }
        env::temp_dir().join("droiddom").join("platform-tools")
    }
}

/// Clears the process-wide cached ADB binary resolution so the next call re-probes all 4 tiers.
pub fn invalidate_adb_resolution_cache() {
    if let Some(cache) = ADB_RESOLUTION_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        *guard = None;
    }
}

fn current_adb_search_context() -> AdbSearchContext {
    let env_adb = env_non_empty("DROIDDOM_ADB");
    let path_dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|raw| {
            env::split_paths(&raw)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();

    let android_home = env_non_empty("ANDROID_HOME").map(PathBuf::from);
    let android_sdk_root = env_non_empty("ANDROID_SDK_ROOT").map(PathBuf::from);
    let local_app_data = env_non_empty("LOCALAPPDATA").map(PathBuf::from);
    let user_profile = env_non_empty("USERPROFILE").map(PathBuf::from);
    let home = env_non_empty("HOME").map(PathBuf::from);

    let sdk_candidates = collect_sdk_scan_candidates(
        env::consts::OS,
        android_home.as_deref(),
        android_sdk_root.as_deref(),
        local_app_data.as_deref(),
        user_profile.as_deref(),
        home.as_deref(),
    );

    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let managed_dir = managed_adb_dir();
    let cwd = env::current_dir().ok();

    AdbSearchContext {
        is_windows: cfg!(target_os = "windows"),
        cwd,
        env_adb,
        path_dirs,
        sdk_candidates,
        exe_dir,
        managed_dir,
    }
}

fn is_cached_adb_still_valid(cached: &AdbResolution) -> bool {
    let env_adb = env_non_empty("DROIDDOM_ADB");
    match (env_adb.as_deref(), cached.source.as_str()) {
        (Some(raw_env), "env") => {
            let abs = absolutize_path(Path::new(raw_env), None);
            if !paths_refer_to_same_entry(&abs, &cached.path) {
                return false;
            }
        }
        (Some(_), _) | (None, "env") => return false,
        (None, _) => {}
    }

    if !cached.path.is_absolute()
        || !is_valid_adb_file_for_os(&cached.path, cfg!(target_os = "windows"))
    {
        return false;
    }

    if cfg!(target_os = "windows") {
        let needs_dlls = matches!(
            cached.source.as_str(),
            "bundled_sibling" | "cached_download"
        ) || cached
            .path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("platform-tools"));
        if needs_dlls && !has_windows_adb_sibling_dlls(&cached.path) {
            return false;
        }
    }
    true
}

/// Resolves the ADB binary via the 4-tier priority chain, probing executability (`adb --version`)
/// and falling through past broken implicit candidates while recording skipped-candidate diagnostics.
/// Explicit invalid `DROIDDOM_ADB` overrides fail fast with `[INVALID_ADB_OVERRIDE]`.
pub fn resolve_adb_binary_with_diagnostics() -> Result<(AdbResolution, Vec<String>), String> {
    let ctx = current_adb_search_context();
    let probe = adb_version_string;
    let (resolved, diagnostics) = resolve_adb_with_context_and_probe(&ctx, Some(&probe))?;
    let cache = ADB_RESOLUTION_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(resolved.clone());
    }
    Ok((resolved, diagnostics))
}

/// Resolves the ADB binary via the 4-tier priority chain (`env` > `path` > `sdk_scan` > `bundled_sibling` > `cached_download`).
/// Existing system / Android Studio ADB installations always take priority over bundled/cached copies to avoid server mismatches.
pub fn resolve_adb_binary() -> Result<AdbResolution, String> {
    let cache = ADB_RESOLUTION_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.as_ref()
        && is_cached_adb_still_valid(cached)
    {
        return Ok(cached.clone());
    }

    resolve_adb_binary_with_diagnostics().map(|(res, _)| res)
}

fn parse_adb_version_output(stdout: &str) -> Option<String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let idx = lines
        .iter()
        .position(|l| l.contains("Android Debug Bridge version"))?;
    let first = lines[idx];
    if let Some(&second) = lines.get(idx + 1)
        && second.starts_with("Version ")
    {
        return Some(format!("{} ({})", first, second));
    }
    Some(first.to_string())
}

/// Executes `<adb_path> --version` and verifies stdout contains `"Android Debug Bridge version"`.
pub fn adb_version_string(adb_path: &Path) -> Result<String, String> {
    if !adb_path.is_file() {
        return Err(format!(
            "ADB binary does not exist: '{}'",
            adb_path.display()
        ));
    }
    let raw = run_process_raw_timeout(adb_path, &[OsStr::new("--version")], &[], 5000, 64 * 1024)
        .map_err(|e| format!("Failed executing '{} --version': {}", adb_path.display(), e))?;
    if !raw.success {
        return Err(format!(
            "'{} --version' failed: {}",
            adb_path.display(),
            format_process_failure("adb", &raw)
        ));
    }
    let stdout = String::from_utf8_lossy(&raw.stdout);
    parse_adb_version_output(&stdout).ok_or_else(|| {
        let preview: String = stdout.trim().chars().take(120).collect();
        format!(
            "'{} --version' did not report 'Android Debug Bridge version' (output: {:?})",
            adb_path.display(),
            preview
        )
    })
}

fn default_managed_adb_url_for_os(os: &str) -> &'static str {
    match os {
        "windows" => OFFICIAL_ADB_ZIP_WINDOWS,
        "macos" => OFFICIAL_ADB_ZIP_MACOS,
        _ => OFFICIAL_ADB_ZIP_LINUX,
    }
}

fn default_managed_adb_url() -> &'static str {
    default_managed_adb_url_for_os(env::consts::OS)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagedAdbSource {
    RemoteUrl(String),
    LocalArchive(PathBuf),
}

fn validate_adb_download_url(raw: &str, allow_insecure_http: bool) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 2048 {
        return Err("Invalid ADB download URL: must be 1..=2048 characters".into());
    }
    if raw.starts_with('-') {
        return Err(format!(
            "Invalid ADB download URL '{}': leading '-' is disallowed",
            raw
        ));
    }
    if raw
        .chars()
        .any(|c| !c.is_ascii() || c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "Invalid ADB download URL '{}': whitespace, control characters, and non-ASCII characters are not allowed",
            raw
        ));
    }
    let has_forbidden_meta = raw.chars().any(|c| {
        matches!(
            c,
            '\'' | '"'
                | '`'
                | '$'
                | ';'
                | '|'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '\\'
                | '*'
                | '!'
                | '^'
        )
    });
    if has_forbidden_meta {
        return Err(format!(
            "Invalid ADB download URL '{}': shell metacharacters are not allowed",
            raw
        ));
    }
    let after_scheme = if let Some(rest) = raw.strip_prefix("https://") {
        rest
    } else if let Some(rest) = raw.strip_prefix("http://") {
        if allow_insecure_http {
            rest
        } else {
            return Err(format!(
                "Refusing insecure plaintext http:// ADB download URL '{}'. Use an https:// mirror, supply a local .zip archive path, or explicitly opt in with --allow-insecure-http (recommended with --sha256 <digest>).",
                raw
            ));
        }
    } else {
        return Err(format!(
            "Invalid ADB download URL '{}': scheme must be https:// (or pass an existing local .zip file path)",
            raw
        ));
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.starts_with('.')
        || authority.starts_with('-')
        || authority.contains('@')
    {
        return Err(format!(
            "Invalid ADB download URL '{}': missing or malformed host",
            raw
        ));
    }
    Ok(raw.to_string())
}

fn looks_like_uri_scheme(raw: &str) -> bool {
    if let Some((scheme, _)) = raw.split_once("://") {
        return !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    }
    raw.to_ascii_lowercase().starts_with("javascript:")
}

fn resolve_managed_adb_source(
    custom_url: Option<&str>,
    env_url: Option<&str>,
    default_url: &str,
    allow_insecure_http: bool,
) -> Result<ManagedAdbSource, String> {
    let chosen = match custom_url {
        Some(raw) => raw,
        None => match env_url {
            Some(raw) if !raw.trim().is_empty() => raw,
            _ => default_url,
        },
    };
    let trimmed = normalize_env_path(chosen);
    if trimmed.is_empty() {
        return Err("Invalid ADB download source: must not be empty".into());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "Invalid ADB download source '{}': leading '-' is disallowed",
            trimmed
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(format!(
            "Invalid ADB download source '{}': control characters are not allowed",
            trimmed
        ));
    }

    if !looks_like_uri_scheme(trimmed) {
        let local_path = Path::new(trimmed);
        if local_path.is_file() {
            let is_zip = local_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
            if !is_zip {
                return Err(format!(
                    "Local ADB archive '{}' must be a .zip file (Android Platform-Tools ZIP).",
                    local_path.display()
                ));
            }
            return Ok(ManagedAdbSource::LocalArchive(absolutize_path(
                local_path, None,
            )));
        }
        let looks_like_local_path = trimmed.ends_with(".zip")
            || trimmed.ends_with(".ZIP")
            || trimmed.starts_with('/')
            || trimmed.starts_with("./")
            || trimmed.starts_with(".\\")
            || trimmed.contains('\\')
            || (trimmed.len() >= 3
                && trimmed.as_bytes()[0].is_ascii_alphabetic()
                && trimmed.as_bytes()[1] == b':');
        if looks_like_local_path {
            return Err(format!(
                "Local ADB archive '{}' does not exist or is not a file. Verify the path or pass an https:// mirror URL.",
                trimmed
            ));
        }
    }

    let valid_url = validate_adb_download_url(trimmed, allow_insecure_http)?;
    Ok(ManagedAdbSource::RemoteUrl(valid_url))
}

fn normalize_expected_sha256(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed)
        .trim();
    if stripped.len() != 64 || !stripped.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "Invalid --sha256 digest '{}': expected 64 hexadecimal characters",
            raw
        ));
    }
    Ok(stripped.to_ascii_lowercase())
}

fn verify_archive_sha256(
    archive_path: &Path,
    expected_sha256: Option<&str>,
    source_label: &str,
) -> Result<(String, Vec<u8>), String> {
    let meta = fs::metadata(archive_path).map_err(|e| {
        format!(
            "Failed inspecting Platform-Tools archive '{}': {}",
            archive_path.display(),
            e
        )
    })?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(format!(
            "Platform-Tools archive '{}' is missing or empty",
            archive_path.display()
        ));
    }
    if meta.len() > MAX_MANAGED_ADB_ZIP_BYTES {
        return Err(format!(
            "Platform-Tools archive '{}' exceeds maximum allowed size ({} bytes > {} bytes)",
            archive_path.display(),
            meta.len(),
            MAX_MANAGED_ADB_ZIP_BYTES
        ));
    }
    let bytes = fs::read(archive_path).map_err(|e| {
        format!(
            "Failed reading Platform-Tools archive '{}': {}",
            archive_path.display(),
            e
        )
    })?;
    let actual = sha256_hex(&bytes);
    if let Some(expected) = expected_sha256
        && actual != expected
    {
        return Err(format!(
            "SHA-256 digest mismatch for Platform-Tools archive '{}': expected {}, got {}. Refusing to extract or execute unverified archive.",
            source_label, expected, actual
        ));
    }
    Ok((actual, bytes))
}

fn read_le_u16(buf: &[u8], off: usize) -> Option<u16> {
    let end = off.checked_add(2)?;
    let slice = buf.get(off..end)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_le_u32(buf: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let slice = buf.get(off..end)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn validate_zip_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("ZIP archive contains an empty entry path".into());
    }
    if name.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(format!(
            "ZIP archive entry '{}' contains disallowed control characters",
            name
        ));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(format!(
            "Refusing ZIP entry '{}': absolute paths are not allowed (zip-slip protection)",
            name
        ));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "Refusing ZIP entry '{}': Windows drive-prefixed paths are not allowed (zip-slip protection)",
            name
        ));
    }
    for seg in name.split(['/', '\\']) {
        if seg == ".." {
            return Err(format!(
                "Refusing ZIP entry '{}': parent directory traversal ('..') is not allowed (zip-slip protection)",
                name
            ));
        }
    }
    Ok(())
}

/// Validates ZIP central directory and local file header entries BEFORE invoking any extractor:
/// rejects spoofed EOCD signatures in ZIP comments, ZIP64 sentinels, LFH/CD filename mismatches,
/// zip-slip traversal, absolute/drive paths, Unix symlink entries, and zip bombs.
fn validate_zip_archive_entries(zip_bytes: &[u8]) -> Result<(), String> {
    const EOCD_SIG: u32 = 0x0605_4b50;
    const CD_SIG: u32 = 0x0201_4b50;
    const LFH_SIG: u32 = 0x0403_4b50;
    const UNIX_SYMLINK_MASK: u32 = 0o170000;
    const UNIX_SYMLINK_MODE: u32 = 0o120000;

    if zip_bytes.len() < 22 {
        return Err("Platform-Tools archive is too small to be a valid ZIP file".into());
    }

    let search_start = zip_bytes.len().saturating_sub(22 + 65_535);
    let mut matched_eocd: Option<(usize, usize, usize, usize)> = None;
    let mut saw_zip64_sentinel = false;
    let mut saw_empty_eocd = false;
    let mut first_candidate_err: Option<String> = None;

    for i in (search_start..=zip_bytes.len() - 22).rev() {
        if read_le_u32(zip_bytes, i) != Some(EOCD_SIG) {
            continue;
        }
        let comment_len = read_le_u16(zip_bytes, i + 20).unwrap_or(0) as usize;
        if i + 22 + comment_len != zip_bytes.len() {
            continue;
        }

        let disk_num = read_le_u16(zip_bytes, i + 4).unwrap_or(0);
        let cd_start_disk = read_le_u16(zip_bytes, i + 6).unwrap_or(0);
        let disk_entries = read_le_u16(zip_bytes, i + 8).unwrap_or(0);
        let total_entries_u16 = read_le_u16(zip_bytes, i + 10).unwrap_or(0);
        let cd_size_u32 = read_le_u32(zip_bytes, i + 12).unwrap_or(0);
        let cd_offset_u32 = read_le_u32(zip_bytes, i + 16).unwrap_or(0);

        if disk_num == u16::MAX
            || cd_start_disk == u16::MAX
            || disk_entries == u16::MAX
            || total_entries_u16 == u16::MAX
            || cd_size_u32 == u32::MAX
            || cd_offset_u32 == u32::MAX
        {
            saw_zip64_sentinel = true;
            continue;
        }

        if disk_num != 0 || cd_start_disk != 0 || disk_entries != total_entries_u16 {
            first_candidate_err.get_or_insert_with(|| {
                "Refusing multi-disk or mismatched-count Platform-Tools ZIP archive".to_string()
            });
            continue;
        }

        let total_entries = total_entries_u16 as usize;
        let cd_size = cd_size_u32 as usize;
        let cd_offset = cd_offset_u32 as usize;

        if total_entries == 0 {
            if cd_size == 0 && cd_offset <= i {
                saw_empty_eocd = true;
            }
            continue;
        }

        let Some(cd_end) = cd_offset.checked_add(cd_size) else {
            first_candidate_err
                .get_or_insert_with(|| "ZIP central directory bounds overflow".to_string());
            continue;
        };
        if cd_end > i || cd_size < 46 {
            first_candidate_err.get_or_insert_with(|| {
                "Malformed ZIP archive: central directory exceeds archive bounds".to_string()
            });
            continue;
        }
        if read_le_u32(zip_bytes, cd_offset) != Some(CD_SIG) {
            first_candidate_err.get_or_insert_with(|| {
                "Malformed ZIP archive: invalid central directory header signature".to_string()
            });
            continue;
        }

        matched_eocd = Some((i, total_entries, cd_size, cd_offset));
        break;
    }

    let (_eocd, total_entries, cd_size, cd_offset) = match matched_eocd {
        Some(found) => found,
        None => {
            if saw_zip64_sentinel {
                return Err(
                    "Refusing unsupported ZIP64 Platform-Tools archive (ZIP64 sentinel detected in EOCD)"
                        .into(),
                );
            }
            if saw_empty_eocd {
                return Err("Platform-Tools ZIP archive contains no entries".into());
            }
            if let Some(err) = first_candidate_err {
                return Err(err);
            }
            return Err(
                "Platform-Tools archive is not a valid ZIP file (missing End of Central Directory)"
                    .into(),
            );
        }
    };

    if total_entries > MAX_ZIP_ENTRIES {
        return Err(format!(
            "Refusing Platform-Tools ZIP archive with {} entries (limit {})",
            total_entries, MAX_ZIP_ENTRIES
        ));
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| "ZIP central directory bounds overflow".to_string())?;

    let mut pos = cd_offset;
    let mut total_uncompressed: u64 = 0;
    for _ in 0..total_entries {
        if pos.checked_add(46).is_none_or(|end| end > cd_end) {
            return Err("Malformed ZIP archive: truncated central directory entry".into());
        }
        if read_le_u32(zip_bytes, pos) != Some(CD_SIG) {
            return Err("Malformed ZIP archive: invalid central directory header signature".into());
        }
        let version_made_by = read_le_u16(zip_bytes, pos + 4).unwrap_or(0);
        let compressed_size_u32 = read_le_u32(zip_bytes, pos + 20).unwrap_or(0);
        let uncompressed_size_u32 = read_le_u32(zip_bytes, pos + 24).unwrap_or(0);
        let name_len = read_le_u16(zip_bytes, pos + 28).unwrap_or(0) as usize;
        let extra_len = read_le_u16(zip_bytes, pos + 30).unwrap_or(0) as usize;
        let comment_len = read_le_u16(zip_bytes, pos + 32).unwrap_or(0) as usize;
        let disk_start = read_le_u16(zip_bytes, pos + 34).unwrap_or(0);
        let external_attrs = read_le_u32(zip_bytes, pos + 38).unwrap_or(0);
        let local_header_offset_u32 = read_le_u32(zip_bytes, pos + 42).unwrap_or(0);

        if compressed_size_u32 == u32::MAX
            || uncompressed_size_u32 == u32::MAX
            || local_header_offset_u32 == u32::MAX
            || disk_start == u16::MAX
        {
            return Err(
                "Refusing unsupported ZIP64 entry sentinel in Platform-Tools ZIP central directory"
                    .into(),
            );
        }

        let uncompressed_size = uncompressed_size_u32 as u64;
        total_uncompressed = total_uncompressed.saturating_add(uncompressed_size);
        if total_uncompressed > MAX_ZIP_UNCOMPRESSED_BYTES {
            return Err(format!(
                "Refusing Platform-Tools ZIP archive: uncompressed size exceeds {} bytes limit",
                MAX_ZIP_UNCOMPRESSED_BYTES
            ));
        }

        let name_start = pos + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "ZIP entry name length overflow".to_string())?;
        if name_end > cd_end {
            return Err("Malformed ZIP archive: entry name extends past central directory".into());
        }
        let cd_name_bytes = &zip_bytes[name_start..name_end];
        let name = std::str::from_utf8(cd_name_bytes)
            .map_err(|_| "Refusing ZIP archive with non-UTF-8 entry name".to_string())?;
        validate_zip_entry_name(name)?;

        let host_os = version_made_by >> 8;
        let unix_mode = (external_attrs >> 16) & UNIX_SYMLINK_MASK;
        if (host_os == 3 || host_os == 19) && unix_mode == UNIX_SYMLINK_MODE {
            return Err(format!(
                "Refusing ZIP entry '{}': symbolic links are not allowed in managed ADB archive",
                name
            ));
        }

        // Cross-verify corresponding Local File Header (LFH) to block LFH/CD filename mismatch zip-slip (`X-P2-20`)
        let lfh_off = local_header_offset_u32 as usize;
        if lfh_off.checked_add(30).is_none_or(|end| end > cd_offset) {
            return Err(format!(
                "Malformed ZIP archive: local file header for '{}' exceeds archive bounds",
                name
            ));
        }
        if read_le_u32(zip_bytes, lfh_off) != Some(LFH_SIG) {
            return Err(format!(
                "Malformed ZIP archive: invalid local file header signature for '{}'",
                name
            ));
        }
        let lfh_comp_size = read_le_u32(zip_bytes, lfh_off + 18).unwrap_or(0);
        let lfh_uncomp_size = read_le_u32(zip_bytes, lfh_off + 22).unwrap_or(0);
        if lfh_comp_size == u32::MAX || lfh_uncomp_size == u32::MAX {
            return Err(format!(
                "Refusing unsupported ZIP64 sentinel in local file header for '{}'",
                name
            ));
        }
        let lfh_name_len = read_le_u16(zip_bytes, lfh_off + 26).unwrap_or(0) as usize;
        let lfh_extra_len = read_le_u16(zip_bytes, lfh_off + 28).unwrap_or(0) as usize;
        let lfh_name_start = lfh_off + 30;
        let lfh_name_end = lfh_name_start
            .checked_add(lfh_name_len)
            .ok_or_else(|| "ZIP local file header name length overflow".to_string())?;
        if lfh_name_end
            .checked_add(lfh_extra_len)
            .is_none_or(|end| end > cd_offset)
        {
            return Err(format!(
                "Malformed ZIP archive: local file header metadata for '{}' exceeds central directory offset",
                name
            ));
        }
        let lfh_name_bytes = &zip_bytes[lfh_name_start..lfh_name_end];
        if lfh_name_bytes != cd_name_bytes {
            return Err(format!(
                "Refusing ZIP archive: local file header filename does not match central directory entry '{}' (LFH/CD mismatch protection)",
                name
            ));
        }

        let next_pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| "ZIP central directory pointer overflow".to_string())?;
        if next_pos > cd_end {
            return Err("Malformed ZIP archive: central directory entry exceeds bounds".into());
        }
        pos = next_pos;
    }

    if pos != cd_end {
        return Err(
            "Malformed ZIP archive: unexpected trailing bytes inside central directory".into(),
        );
    }

    Ok(())
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn format_process_failure(tool: &str, raw: &AdbRawOutput) -> String {
    let stderr = String::from_utf8_lossy(&raw.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    match (stderr.is_empty(), stdout.is_empty()) {
        (false, _) => stderr,
        (true, false) => stdout,
        (true, true) => format!(
            "{} exited with status {}",
            tool,
            raw.status_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".into())
        ),
    }
}

fn download_recovery_guidance() -> &'static str {
    if cfg!(target_os = "windows") {
        "Recovery options: (1) Retry with a mirror: `droiddom setup-adb --url https://<mirror>/platform-tools-latest-windows.zip --sha256 <sha256>`; (2) Configure proxy via `HTTPS_PROXY`; (3) Offline install from a downloaded ZIP: `droiddom setup-adb --url C:\\path\\to\\platform-tools.zip`; or (4) Point to an existing binary via `$env:DROIDDOM_ADB = 'C:\\path\\to\\adb.exe'`."
    } else {
        "Recovery options: (1) Retry with a mirror: `droiddom setup-adb --url https://<mirror>/platform-tools.zip --sha256 <sha256>`; (2) Configure proxy via `HTTPS_PROXY`; (3) Offline install from a downloaded ZIP: `droiddom setup-adb --url /path/to/platform-tools.zip`; or (4) Point to an existing binary via `export DROIDDOM_ADB=/path/to/adb`."
    }
}

fn is_protocol_redirect_rejection(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("unsupported protocol")
        || lower.contains("protocol \"http\" not supported")
        || lower.contains("protocol 'http' not supported")
        || lower.contains("disabled in libcurl")
        || lower.contains("refused insecure redirect")
}

#[cfg(target_os = "windows")]
fn download_adb_zip(url: &str, zip_path: &Path, allow_insecure_http: bool) -> Result<(), String> {
    let proto = if allow_insecure_http {
        "=http,https"
    } else {
        "=https"
    };
    let curl_args = [
        OsStr::new("--proto"),
        OsStr::new(proto),
        OsStr::new("--proto-redir"),
        OsStr::new(proto),
        OsStr::new("-fsSL"),
        OsStr::new("--retry"),
        OsStr::new("2"),
        OsStr::new("--connect-timeout"),
        OsStr::new("15"),
        OsStr::new("--max-time"),
        OsStr::new("120"),
        OsStr::new("-o"),
        zip_path.as_os_str(),
        OsStr::new("--"),
        OsStr::new(url),
    ];
    let curl_err =
        match run_process_raw_timeout(Path::new("curl.exe"), &curl_args, &[], 135_000, 64 * 1024) {
            Ok(raw) if raw.success && is_non_empty_file(zip_path) => return Ok(()),
            Ok(raw) => {
                let detail = format_process_failure("curl.exe", &raw);
                if !allow_insecure_http && is_protocol_redirect_rejection(&detail) {
                    let _ = fs::remove_file(zip_path);
                    return Err(format!(
                        "Refused insecure non-HTTPS redirect while downloading '{}': {}. {}",
                        url,
                        detail,
                        download_recovery_guidance()
                    ));
                }
                detail
            }
            Err(e) => e,
        };

    let _ = fs::remove_file(zip_path);
    const PS_SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12; \
        $allowHttp = ($env:DROIDDOM_ALLOW_HTTP -eq '1'); \
        $uri = [Uri]$env:DROIDDOM_DL_URL; \
        for ($hop = 0; $hop -lt 10; $hop++) { \
            if (-not $allowHttp -and $uri.Scheme -ne 'https') { throw \"Refused insecure redirect to $($uri.AbsoluteUri)\" } \
            $req = [Net.HttpWebRequest]::Create($uri); \
            $req.AllowAutoRedirect = $false; \
            $req.Timeout = 120000; \
            $req.ReadWriteTimeout = 120000; \
            $resp = $req.GetResponse(); \
            $code = [int]$resp.StatusCode; \
            if ($code -in 301,302,303,307,308) { \
                $loc = $resp.Headers['Location']; \
                $resp.Close(); \
                if ([string]::IsNullOrWhiteSpace($loc)) { throw 'Redirect missing Location header' } \
                $uri = [Uri]::new($uri, $loc); \
                continue; \
            } \
            $inStream = $resp.GetResponseStream(); \
            $outStream = [IO.File]::Create($env:DROIDDOM_DL_OUT); \
            try { $inStream.CopyTo($outStream) } finally { $outStream.Dispose(); $inStream.Dispose(); $resp.Close() } \
            exit 0; \
        } \
        throw 'Too many HTTP redirects'";
    let ps_args = [
        OsStr::new("-NoProfile"),
        OsStr::new("-NonInteractive"),
        OsStr::new("-ExecutionPolicy"),
        OsStr::new("Bypass"),
        OsStr::new("-Command"),
        OsStr::new(PS_SCRIPT),
    ];
    let allow_flag = if allow_insecure_http { "1" } else { "0" };
    let ps_envs = [
        ("DROIDDOM_DL_URL", OsStr::new(url)),
        ("DROIDDOM_DL_OUT", zip_path.as_os_str()),
        ("DROIDDOM_ALLOW_HTTP", OsStr::new(allow_flag)),
    ];
    match run_process_raw_timeout(
        Path::new("powershell.exe"),
        &ps_args,
        &ps_envs,
        135_000,
        64 * 1024,
    ) {
        Ok(raw) if raw.success && is_non_empty_file(zip_path) => Ok(()),
        Ok(raw) => Err(format!(
            "Failed downloading Android Platform-Tools from '{}': curl.exe failed ({}); PowerShell fallback failed ({}). {}",
            url,
            curl_err,
            format_process_failure("powershell.exe", &raw),
            download_recovery_guidance()
        )),
        Err(ps_err) => Err(format!(
            "Failed downloading Android Platform-Tools from '{}': curl.exe failed ({}); PowerShell fallback failed ({}). {}",
            url,
            curl_err,
            ps_err,
            download_recovery_guidance()
        )),
    }
}

#[cfg(not(target_os = "windows"))]
fn download_adb_zip(url: &str, zip_path: &Path, allow_insecure_http: bool) -> Result<(), String> {
    let proto = if allow_insecure_http {
        "=http,https"
    } else {
        "=https"
    };
    let curl_args = [
        OsStr::new("--proto"),
        OsStr::new(proto),
        OsStr::new("--proto-redir"),
        OsStr::new(proto),
        OsStr::new("-fsSL"),
        OsStr::new("--retry"),
        OsStr::new("2"),
        OsStr::new("--connect-timeout"),
        OsStr::new("15"),
        OsStr::new("--max-time"),
        OsStr::new("120"),
        OsStr::new("-o"),
        zip_path.as_os_str(),
        OsStr::new("--"),
        OsStr::new(url),
    ];
    let curl_err =
        match run_process_raw_timeout(Path::new("curl"), &curl_args, &[], 135_000, 64 * 1024) {
            Ok(raw) if raw.success && is_non_empty_file(zip_path) => return Ok(()),
            Ok(raw) => {
                let detail = format_process_failure("curl", &raw);
                if !allow_insecure_http && is_protocol_redirect_rejection(&detail) {
                    let _ = fs::remove_file(zip_path);
                    return Err(format!(
                        "Refused insecure non-HTTPS redirect while downloading '{}': {}. {}",
                        url,
                        detail,
                        download_recovery_guidance()
                    ));
                }
                detail
            }
            Err(e) => e,
        };

    let _ = fs::remove_file(zip_path);
    let mut wget_args: Vec<&OsStr> = vec![
        OsStr::new("-q"),
        OsStr::new("--tries=2"),
        OsStr::new("--timeout=30"),
    ];
    if !allow_insecure_http {
        // Prevent wget from silently following a downgrade redirect to plaintext http://
        wget_args.push(OsStr::new("--max-redirect=0"));
    }
    wget_args.extend([
        OsStr::new("-O"),
        zip_path.as_os_str(),
        OsStr::new("--"),
        OsStr::new(url),
    ]);
    match run_process_raw_timeout(Path::new("wget"), &wget_args, &[], 135_000, 64 * 1024) {
        Ok(raw) if raw.success && is_non_empty_file(zip_path) => Ok(()),
        Ok(raw) => Err(format!(
            "Failed downloading Android Platform-Tools from '{}': curl failed ({}); wget fallback failed ({}). {}",
            url,
            curl_err,
            format_process_failure("wget", &raw),
            download_recovery_guidance()
        )),
        Err(wget_err) => Err(format!(
            "Failed downloading Android Platform-Tools from '{}': curl failed ({}); wget fallback failed ({}). {}",
            url,
            curl_err,
            wget_err,
            download_recovery_guidance()
        )),
    }
}

fn validate_extracted_tree_recursive(dir: &Path, canon_root: &Path) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| {
        format!(
            "Failed scanning extracted directory '{}': {}",
            dir.display(),
            e
        )
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("Failed reading extracted entry: {}", e))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| {
            format!(
                "Failed inspecting extracted entry '{}': {}",
                path.display(),
                e
            )
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!(
                "Refusing unexpected symbolic link '{}' in extracted Platform-Tools archive",
                path.display()
            ));
        }
        let canon = fs::canonicalize(&path).map_err(|e| {
            format!(
                "Failed canonicalizing extracted entry '{}': {}",
                path.display(),
                e
            )
        })?;
        if !canon.starts_with(canon_root) {
            return Err(format!(
                "Refusing extracted entry '{}' outside staging root '{}' (zip-slip protection)",
                path.display(),
                canon_root.display()
            ));
        }
        if ft.is_dir() {
            validate_extracted_tree_recursive(&path, canon_root)?;
        } else if !ft.is_file() {
            return Err(format!(
                "Refusing non-regular entry '{}' in extracted Platform-Tools archive",
                path.display()
            ));
        }
    }
    Ok(())
}

fn validate_extracted_tree(extract_root: &Path) -> Result<(), String> {
    let root_meta = fs::symlink_metadata(extract_root).map_err(|e| {
        format!(
            "Failed inspecting staging root '{}': {}",
            extract_root.display(),
            e
        )
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(format!(
            "Staging root '{}' is not a regular directory",
            extract_root.display()
        ));
    }
    let canon_root = fs::canonicalize(extract_root).map_err(|e| {
        format!(
            "Failed canonicalizing staging root '{}': {}",
            extract_root.display(),
            e
        )
    })?;
    validate_extracted_tree_recursive(extract_root, &canon_root)
}

#[cfg(target_os = "windows")]
fn extract_adb_zip_fresh(zip_path: &Path, staging_parent: &Path) -> Result<TempDirGuard, String> {
    let try1 = TempDirGuard::create_in(staging_parent, "extract_tar")?;
    let tar_args = [
        OsStr::new("-xf"),
        zip_path.as_os_str(),
        OsStr::new("-C"),
        try1.path().as_os_str(),
    ];
    let tar_err =
        match run_process_raw_timeout(Path::new("tar.exe"), &tar_args, &[], 60_000, 64 * 1024) {
            Ok(raw) if raw.success => match validate_extracted_tree(try1.path()) {
                Ok(()) => return Ok(try1),
                Err(v_err) => {
                    drop(try1);
                    return Err(v_err);
                }
            },
            Ok(raw) => format_process_failure("tar.exe", &raw),
            Err(e) => e,
        };
    drop(try1);

    // Fresh isolated directory for fallback extractor (never reuse dirty attempt dir)
    let try2 = TempDirGuard::create_in(staging_parent, "extract_ps")?;
    const PS_EXPAND: &str = "$ErrorActionPreference = 'Stop'; \
        $ProgressPreference = 'SilentlyContinue'; \
        Expand-Archive -LiteralPath $env:DROIDDOM_ZIP_IN -DestinationPath $env:DROIDDOM_ZIP_OUT -Force";
    let ps_args = [
        OsStr::new("-NoProfile"),
        OsStr::new("-NonInteractive"),
        OsStr::new("-ExecutionPolicy"),
        OsStr::new("Bypass"),
        OsStr::new("-Command"),
        OsStr::new(PS_EXPAND),
    ];
    let ps_envs = [
        ("DROIDDOM_ZIP_IN", zip_path.as_os_str()),
        ("DROIDDOM_ZIP_OUT", try2.path().as_os_str()),
    ];
    match run_process_raw_timeout(
        Path::new("powershell.exe"),
        &ps_args,
        &ps_envs,
        60_000,
        64 * 1024,
    ) {
        Ok(raw) if raw.success => {
            validate_extracted_tree(try2.path())?;
            Ok(try2)
        }
        Ok(raw) => Err(format!(
            "Failed extracting Platform-Tools archive: tar.exe failed ({}); PowerShell Expand-Archive failed ({})",
            tar_err,
            format_process_failure("powershell.exe", &raw)
        )),
        Err(ps_err) => Err(format!(
            "Failed extracting Platform-Tools archive: tar.exe failed ({}); PowerShell Expand-Archive failed ({})",
            tar_err, ps_err
        )),
    }
}

#[cfg(not(target_os = "windows"))]
fn extract_adb_zip_fresh(zip_path: &Path, staging_parent: &Path) -> Result<TempDirGuard, String> {
    let try1 = TempDirGuard::create_in(staging_parent, "extract_unzip")?;
    let unzip_args = [
        OsStr::new("-oq"),
        zip_path.as_os_str(),
        OsStr::new("-d"),
        try1.path().as_os_str(),
    ];
    let unzip_err =
        match run_process_raw_timeout(Path::new("unzip"), &unzip_args, &[], 60_000, 64 * 1024) {
            Ok(raw) if raw.success => match validate_extracted_tree(try1.path()) {
                Ok(()) => return Ok(try1),
                Err(v_err) => {
                    drop(try1);
                    return Err(v_err);
                }
            },
            Ok(raw) => format_process_failure("unzip", &raw),
            Err(e) => e,
        };
    drop(try1);

    // Fresh isolated directory for fallback extractor (never reuse dirty attempt dir)
    let try2 = TempDirGuard::create_in(staging_parent, "extract_pyzip")?;
    let py_args = [
        OsStr::new("-m"),
        OsStr::new("zipfile"),
        OsStr::new("-e"),
        zip_path.as_os_str(),
        try2.path().as_os_str(),
    ];
    match run_process_raw_timeout(Path::new("python3"), &py_args, &[], 60_000, 64 * 1024) {
        Ok(raw) if raw.success => {
            validate_extracted_tree(try2.path())?;
            Ok(try2)
        }
        Ok(raw) => Err(format!(
            "Failed extracting Platform-Tools archive: unzip failed ({}); python3 zipfile fallback failed ({})",
            unzip_err,
            format_process_failure("python3", &raw)
        )),
        Err(py_err) => Err(format!(
            "Failed extracting Platform-Tools archive: unzip failed ({}); python3 zipfile fallback failed ({})",
            unzip_err, py_err
        )),
    }
}

fn copy_extracted_regular_file_checked(
    extract_root: &Path,
    src: &Path,
    dst: &Path,
) -> Result<(), String> {
    let rel = src.strip_prefix(extract_root).map_err(|_| {
        format!(
            "Refusing path '{}' outside extraction staging directory '{}'",
            src.display(),
            extract_root.display()
        )
    })?;
    let mut cur = extract_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                let meta = fs::symlink_metadata(&cur).map_err(|e| {
                    format!(
                        "Required entry '{}' missing in extracted Platform-Tools archive: {}",
                        cur.display(),
                        e
                    )
                })?;
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "Refusing symlink component '{}' in extracted Platform-Tools archive",
                        cur.display()
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "Refusing unexpected path component in '{}'",
                    src.display()
                ));
            }
        }
    }

    let meta = fs::symlink_metadata(src).map_err(|e| {
        format!(
            "Required file '{}' missing in extracted Platform-Tools archive: {}",
            src.display(),
            e
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "Refusing unexpected non-regular entry '{}' in extracted archive",
            src.display()
        ));
    }
    let canon_root = fs::canonicalize(extract_root).map_err(|e| {
        format!(
            "Failed canonicalizing staging dir '{}': {}",
            extract_root.display(),
            e
        )
    })?;
    let canon_src = fs::canonicalize(src).map_err(|e| {
        format!(
            "Failed canonicalizing extracted file '{}': {}",
            src.display(),
            e
        )
    })?;
    if !canon_src.starts_with(&canon_root) {
        return Err(format!(
            "Refusing extracted file '{}' resolving outside staging directory '{}'",
            src.display(),
            canon_root.display()
        ));
    }
    let bytes = fs::read(&canon_src)
        .map_err(|e| format!("Failed reading extracted file '{}': {}", src.display(), e))?;
    atomic_write_file(dst, &bytes)
}

fn stage_extracted_adb_files(extract_dir: &Path, version_dir: &Path) -> Result<PathBuf, String> {
    let nested = extract_dir.join("platform-tools");
    let src_dir = if nested.join(ADB_EXE_NAME).is_file() {
        nested
    } else {
        extract_dir.to_path_buf()
    };

    fs::create_dir_all(version_dir).map_err(|e| {
        format!(
            "Failed creating versioned managed ADB directory '{}': {}",
            version_dir.display(),
            e
        )
    })?;

    let notice_src = src_dir.join("NOTICE.txt");
    if notice_src.is_file() {
        let _ = copy_extracted_regular_file_checked(
            extract_dir,
            &notice_src,
            &version_dir.join("NOTICE.txt"),
        );
    }

    #[cfg(target_os = "windows")]
    {
        for dll in ["AdbWinApi.dll", "AdbWinUsbApi.dll"] {
            copy_extracted_regular_file_checked(
                extract_dir,
                &src_dir.join(dll),
                &version_dir.join(dll),
            )?;
        }
        let dest_adb = version_dir.join("adb.exe");
        copy_extracted_regular_file_checked(extract_dir, &src_dir.join("adb.exe"), &dest_adb)?;
        Ok(dest_adb)
    }

    #[cfg(not(target_os = "windows"))]
    {
        let dest_adb = version_dir.join("adb");
        copy_extracted_regular_file_checked(extract_dir, &src_dir.join("adb"), &dest_adb)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dest_adb, fs::Permissions::from_mode(0o755)).map_err(|e| {
                format!(
                    "Failed marking '{}' executable (chmod 0755): {}",
                    dest_adb.display(),
                    e
                )
            })?;
        }
        #[cfg(target_os = "macos")]
        {
            let _ = run_process_raw_timeout(
                Path::new("xattr"),
                &[
                    OsStr::new("-d"),
                    OsStr::new("com.apple.quarantine"),
                    dest_adb.as_os_str(),
                ],
                &[],
                3000,
                4096,
            );
        }
        Ok(dest_adb)
    }
}

fn acquire_setup_adb_lock() -> Result<OsFileLock, String> {
    let lock_path = private_state_dir().join("droiddom_setup_adb.lock");
    let deadline = Instant::now() + Duration::from_millis(SETUP_ADB_LOCK_WAIT_MS);
    let meta = format!("pid={} op=setup-adb\n", std::process::id());
    loop {
        match OsFileLock::try_acquire(&lock_path, &meta) {
            Ok(lock) => return Ok(lock),
            Err(OsFileLockError::Contended(holder)) => {
                if Instant::now() >= deadline {
                    let suffix = if holder.is_empty() {
                        String::new()
                    } else {
                        format!(" (held by {})", holder)
                    };
                    return Err(format!(
                        "Timed out waiting for another `setup-adb` operation to finish{}",
                        suffix
                    ));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(OsFileLockError::Io(e)) => {
                return Err(format!(
                    "Failed acquiring managed ADB setup lock '{}': {}",
                    lock_path.display(),
                    e
                ));
            }
        }
    }
}

fn prune_old_managed_versions(versions_dir: &Path, keep_current: &str, keep_prev: Option<&str>) {
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == keep_current || keep_prev.is_some_and(|p| p == name_str) {
            continue;
        }
        let _ = fs::remove_dir_all(entry.path());
    }
}

fn copy_local_archive_to_private_stage(
    local: &Path,
    stage_dir: &Path,
    max_bytes: u64,
) -> Result<PathBuf, String> {
    let src_file = fs::File::open(local).map_err(|e| {
        format!(
            "Failed opening local Platform-Tools archive '{}': {}",
            local.display(),
            e
        )
    })?;
    let meta = src_file.metadata().map_err(|e| {
        format!(
            "Failed inspecting local Platform-Tools archive '{}': {}",
            local.display(),
            e
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "Local Platform-Tools archive '{}' is not a regular file",
            local.display()
        ));
    }

    let staged_zip = stage_dir.join("platform-tools.zip");
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut dst_file = opts.open(&staged_zip).map_err(|e| {
        format!(
            "Failed creating private staged archive '{}': {}",
            staged_zip.display(),
            e
        )
    })?;

    let mut limited = src_file.take(max_bytes.saturating_add(1));
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        match limited.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n as u64);
                if total > max_bytes {
                    drop(dst_file);
                    let _ = fs::remove_file(&staged_zip);
                    return Err(format!(
                        "Platform-Tools archive '{}' exceeds maximum allowed size (> {} bytes)",
                        local.display(),
                        max_bytes
                    ));
                }
                if let Err(e) = dst_file.write_all(&buf[..n]) {
                    drop(dst_file);
                    let _ = fs::remove_file(&staged_zip);
                    return Err(format!(
                        "Failed writing private staged archive '{}': {}",
                        staged_zip.display(),
                        e
                    ));
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                drop(dst_file);
                let _ = fs::remove_file(&staged_zip);
                return Err(format!(
                    "Failed reading local Platform-Tools archive '{}': {}",
                    local.display(),
                    e
                ));
            }
        }
    }
    if total == 0 {
        drop(dst_file);
        let _ = fs::remove_file(&staged_zip);
        return Err(format!(
            "Platform-Tools archive '{}' is empty",
            local.display()
        ));
    }
    if let Err(e) = dst_file.flush() {
        drop(dst_file);
        let _ = fs::remove_file(&staged_zip);
        return Err(format!(
            "Failed flushing private staged archive '{}': {}",
            staged_zip.display(),
            e
        ));
    }
    Ok(staged_zip)
}

/// Downloads/installs Android Platform-Tools ADB runtime atomically into `managed_adb_dir()`.
/// - Enforces HTTPS for both initial URL and redirects unless `allow_insecure_http` is true or
///   `custom_url` points to a local `.zip` file.
/// - Verifies `expected_sha256` (or `DROIDDOM_ADB_SHA256`) BEFORE extraction or execution.
/// - Serializes installs with `OsFileLock`, validates every ZIP entry & extracted path against
///   zip-slip and symlinks, verifies `adb --version` inside a versioned staging directory FIRST,
///   and atomically flips `current.txt` so `--force` never destroys an existing working ADB.
pub fn install_managed_adb(
    custom_url: Option<&str>,
    expected_sha256: Option<&str>,
    allow_insecure_http: bool,
    force: bool,
) -> Result<AdbResolution, String> {
    let env_url = env_non_empty("DROIDDOM_ADB_URL");
    let source = resolve_managed_adb_source(
        custom_url,
        env_url.as_deref(),
        default_managed_adb_url(),
        allow_insecure_http,
    )?;

    let env_sha = env_non_empty("DROIDDOM_ADB_SHA256");
    let normalized_expected_sha = match expected_sha256
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(env_sha.as_deref())
    {
        Some(raw) => Some(normalize_expected_sha256(raw)?),
        None => None,
    };

    let _setup_lock = acquire_setup_adb_lock()?;

    let dest_dir = managed_adb_dir();
    if !force && custom_url.is_none() && normalized_expected_sha.is_none() {
        for existing in managed_adb_candidates(&dest_dir, ADB_EXE_NAME) {
            if is_valid_adb_candidate(&existing, cfg!(target_os = "windows"), true)
                && adb_version_string(&existing).is_ok()
            {
                invalidate_adb_resolution_cache();
                return Ok(AdbResolution {
                    path: existing,
                    source: "cached_download".to_string(),
                });
            }
        }
    }

    let stage = TempDirGuard::create("droiddom_adb_stage")?;
    let (zip_path, source_label) = match &source {
        ManagedAdbSource::LocalArchive(local) => {
            // Copy external local ZIP into our private 0700 stage dir first so SHA-256, ZIP
            // validation, and extraction all operate on one immutable private snapshot (`X-BUG-P1-03`).
            let staged_zip = copy_local_archive_to_private_stage(
                local,
                stage.path(),
                MAX_MANAGED_ADB_ZIP_BYTES,
            )?;
            (staged_zip, local.display().to_string())
        }
        ManagedAdbSource::RemoteUrl(url) => {
            let dl_zip = stage.path().join("platform-tools.zip");
            download_adb_zip(url, &dl_zip, allow_insecure_http)?;
            (dl_zip, url.clone())
        }
    };

    // Verify SHA-256 and ZIP central directory BEFORE extraction or execution (`P0-04`, `P2-01`)
    let (actual_sha256, zip_bytes) =
        verify_archive_sha256(&zip_path, normalized_expected_sha.as_deref(), &source_label)?;
    validate_zip_archive_entries(&zip_bytes)?;
    drop(zip_bytes);

    let extracted = extract_adb_zip_fresh(&zip_path, stage.path())?;

    let versions_dir = dest_dir.join("versions");
    fs::create_dir_all(&versions_dir).map_err(|e| {
        format!(
            "Failed creating managed ADB versions directory '{}': {}",
            versions_dir.display(),
            e
        )
    })?;
    let seq = MANAGED_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ver_name = format!("v-{}-{}-{}", &actual_sha256[..12], std::process::id(), seq);
    let ver_dir = versions_dir.join(&ver_name);

    let staged_adb = match stage_extracted_adb_files(extracted.path(), &ver_dir) {
        Ok(p) => p,
        Err(e) => {
            let _ = fs::remove_dir_all(&ver_dir);
            return Err(e);
        }
    };

    // Smoke-test staged binary INSIDE the versioned dir BEFORE flipping atomic pointer (`P1-01`)
    if let Err(e) = adb_version_string(&staged_adb) {
        let _ = fs::remove_dir_all(&ver_dir);
        return Err(format!(
            "Staged managed ADB at '{}' failed `adb --version` verification (previous installation untouched): {}",
            staged_adb.display(),
            e
        ));
    }

    let prev_ver = fs::read_to_string(dest_dir.join("current.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Err(e) = atomic_write_file(&dest_dir.join("current.txt"), ver_name.as_bytes()) {
        let _ = fs::remove_dir_all(&ver_dir);
        return Err(format!(
            "Failed atomically activating managed ADB version '{}' (previous installation untouched): {}",
            ver_name, e
        ));
    }

    prune_old_managed_versions(&versions_dir, &ver_name, prev_ver.as_deref());
    invalidate_adb_resolution_cache();
    Ok(AdbResolution {
        path: staged_adb,
        source: "cached_download".to_string(),
    })
}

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

/// Validates and normalizes a remote `file rm` path, collapsing repeated slashes and stripping
/// all trailing slashes (rejecting `"/"`), while preserving any legitimate trailing spaces in
/// directory/file names (`X-P0-05`).
fn normalize_and_validate_safe_rm_path(remote_path: &str) -> Result<String, String> {
    if remote_path.is_empty() || remote_path.starts_with(char::is_whitespace) {
        return Err("Refusing `file rm`: path must be non-empty without leading whitespace".into());
    }
    if !remote_path.starts_with('/') {
        return Err(format!(
            "Refusing `file rm` on relative path '{}': must be an absolute device path",
            remote_path
        ));
    }
    if remote_path.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!(
            "Refusing `file rm` on '{}': '.' and '..' path segments are not allowed",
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

    // Collapse repeated slashes and strip ALL trailing slashes BEFORE protected checks
    // and BEFORE passing to POSIX `[ -L ]` / `rm` (`X-P0-05`).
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
    if trimmed.is_empty() || trimmed == "/" {
        return Err(format!(
            "Refusing `file rm` on protected directory '{}'",
            remote_path
        ));
    }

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
        "/efs/",
        "/persist/",
        "/metadata/",
        "/oem/",
        "/cache/",
        "/root/",
        "/bin/",
        "/sbin/",
        "/mnt/",
    ];
    if BLOCKED_PREFIXES.iter().any(|pfx| trimmed.starts_with(pfx)) {
        return Err(format!(
            "Refusing `file rm` inside protected system hierarchy '{}'",
            remote_path
        ));
    }
    if trimmed.starts_with("/data/") && !trimmed.starts_with("/data/local/tmp/") {
        return Err(format!(
            "Refusing `file rm` inside protected /data hierarchy '{}' (only /data/local/tmp/... is allowed under /data/)",
            remote_path
        ));
    }

    Ok(trimmed.to_string())
}

/// Rejects dangerous root/system/storage paths, traversal (`..`), quotes, and shell metacharacters.
pub fn validate_safe_rm_path(remote_path: &str) -> Result<(), String> {
    normalize_and_validate_safe_rm_path(remote_path).map(|_| ())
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

#[cfg(target_os = "windows")]
mod proc_tree {
    use super::apply_no_window;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    pub(super) const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const TASKKILL_WAIT_MS: u64 = 2000;

    #[allow(dead_code)]
    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    fn configure_job_kill_on_close(job: *mut c_void) -> bool {
        if job.is_null() {
            return false;
        }
        unsafe {
            let mut info: JobObjectExtendedLimitInformation = zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            ) != 0
        }
    }

    #[cfg(test)]
    pub(super) fn probe_job_kill_on_close_setup() -> (usize, bool) {
        let sz = size_of::<JobObjectExtendedLimitInformation>();
        let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if job.is_null() {
            return (sz, false);
        }
        let configured = configure_job_kill_on_close(job);
        unsafe {
            let _ = CloseHandle(job);
        }
        (sz, configured)
    }

    pub struct ProcessTreeGuard {
        job: *mut c_void,
        assigned: bool,
    }

    impl ProcessTreeGuard {
        pub fn configure_command(_cmd: &mut Command) {}

        pub fn attach(child: &Child) -> Self {
            let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if job.is_null() {
                return Self {
                    job: std::ptr::null_mut(),
                    assigned: false,
                };
            }
            let _ = configure_job_kill_on_close(job);
            let ok = unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) };
            Self {
                job,
                assigned: ok != 0,
            }
        }

        pub fn terminate_tree(&self, child: &mut Child) {
            if self.assigned && !self.job.is_null() {
                unsafe {
                    let _ = TerminateJobObject(self.job, 1);
                }
            }
            if !self.assigned && matches!(child.try_wait(), Ok(None)) {
                let pid = child.id().to_string();
                let mut tk = Command::new("taskkill.exe");
                apply_no_window(&mut tk);
                if let Ok(mut tk_child) = tk
                    .args(["/PID", &pid, "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let deadline = Instant::now() + Duration::from_millis(TASKKILL_WAIT_MS);
                    loop {
                        match tk_child.try_wait() {
                            Ok(Some(_)) | Err(_) => break,
                            Ok(None) => {
                                if Instant::now() >= deadline {
                                    let _ = tk_child.kill();
                                    let _ = tk_child.try_wait();
                                    break;
                                }
                                thread::sleep(Duration::from_millis(15));
                            }
                        }
                    }
                }
            }
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
        }
    }

    impl Drop for ProcessTreeGuard {
        fn drop(&mut self) {
            if !self.job.is_null() {
                unsafe {
                    let _ = CloseHandle(self.job);
                }
            }
        }
    }
}

#[cfg(unix)]
mod proc_tree {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub struct ProcessTreeGuard {
        pgid: i32,
    }

    impl ProcessTreeGuard {
        pub fn configure_command(cmd: &mut Command) {
            unsafe {
                cmd.pre_exec(|| {
                    if setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        pub fn attach(child: &Child) -> Self {
            Self {
                pgid: child.id() as i32,
            }
        }

        pub fn terminate_tree(&self, child: &mut Child) {
            if self.pgid > 0 {
                unsafe {
                    let _ = kill(-self.pgid, 9);
                }
            }
            let _ = child.kill();
        }
    }
}

#[cfg(not(any(target_os = "windows", unix)))]
mod proc_tree {
    use std::process::{Child, Command};

    pub struct ProcessTreeGuard;

    impl ProcessTreeGuard {
        pub fn configure_command(_cmd: &mut Command) {}
        pub fn attach(_child: &Child) -> Self {
            Self
        }
        pub fn terminate_tree(&self, child: &mut Child) {
            let _ = child.kill();
        }
    }
}

fn reap_child_bounded(child: &mut Child, max_wait_ms: u64) {
    let end = Instant::now() + Duration::from_millis(max_wait_ms);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if Instant::now() >= end {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn recv_pipe_with_deadline(rx: mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Result<Vec<u8>, ()> {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(25));
    match rx.recv_timeout(remaining) {
        Ok(data) => Ok(data),
        Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Vec::new()),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(()),
    }
}

pub(crate) fn run_adb_raw_timeout(args: &[&str], timeout_ms: u64) -> Result<AdbRawOutput, String> {
    run_adb_raw_timeout_with_limit(args, timeout_ms, DEFAULT_ADB_PIPE_LIMIT_BYTES)
}

fn run_process_raw_timeout(
    program: &Path,
    args: &[&OsStr],
    envs: &[(&str, &OsStr)],
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<AdbRawOutput, String> {
    let mut cmd = Command::new(program);
    apply_no_window(&mut cmd);
    proc_tree::ProcessTreeGuard::configure_command(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning '{}': {}", program.display(), e))?;
    let tree_guard = proc_tree::ProcessTreeGuard::attach(&child);

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>();
    let (stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let data = stdout_pipe
            .map(|p| read_pipe_bounded(p, max_bytes))
            .unwrap_or_default();
        let _ = stdout_tx.send(data);
    });
    thread::spawn(move || {
        let data = stderr_pipe
            .map(|p| read_pipe_bounded(p, max_bytes))
            .unwrap_or_default();
        let _ = stderr_tx.send(data);
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    tree_guard.terminate_tree(&mut child);
                    reap_child_bounded(&mut child, 250);
                    return Err(format!(
                        "Command '{}' timed out after {} ms",
                        program.display(),
                        timeout_ms
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
    };

    let Ok(stdout) = recv_pipe_with_deadline(stdout_rx, deadline) else {
        tree_guard.terminate_tree(&mut child);
        return Err(format!(
            "Command '{}' timed out after {} ms while draining stdout pipe",
            program.display(),
            timeout_ms
        ));
    };
    let Ok(stderr) = recv_pipe_with_deadline(stderr_rx, deadline) else {
        tree_guard.terminate_tree(&mut child);
        return Err(format!(
            "Command '{}' timed out after {} ms while draining stderr pipe",
            program.display(),
            timeout_ms
        ));
    };

    Ok(AdbRawOutput {
        status_code: status.code(),
        success: status.success(),
        stdout,
        stderr,
    })
}

const DEFAULT_ADB_SERVER_PORT: u16 = 5037;
const ADB_SERVER_WARM_PROBE_TIMEOUT_MS: u64 = 150;
const ADB_SERVER_WARM_IO_TIMEOUT_MS: u64 = 250;
const ADB_SERVER_WARM_START_TIMEOUT_MS: u64 = 15_000;

fn adb_server_port_from_str(raw: Option<&str>) -> u16 {
    raw.map(str::trim)
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_ADB_SERVER_PORT)
}

fn configured_adb_server_port() -> u16 {
    let raw = env::var("ANDROID_ADB_SERVER_PORT").ok();
    adb_server_port_from_str(raw.as_deref())
}

/// Probes `127.0.0.1:<port>` with an actual ADB smart-socket handshake (`000chost:version` -> `OKAY`)
/// so a half-initialized `adb fork-server` socket is never treated as warm (`X-P0-07`).
fn adb_protocol_ready(port: u16, connect_timeout_ms: u64, io_timeout_ms: u64) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) =
        TcpStream::connect_timeout(&addr, Duration::from_millis(connect_timeout_ms))
    else {
        return false;
    };
    let _ = stream.set_nodelay(true);
    let io_to = Some(Duration::from_millis(io_timeout_ms));
    let _ = stream.set_read_timeout(io_to);
    let _ = stream.set_write_timeout(io_to);
    if stream.write_all(b"000chost:version").is_err() || stream.flush().is_err() {
        return false;
    }
    let mut resp = [0u8; 4];
    stream.read_exact(&mut resp).is_ok() && &resp == b"OKAY"
}

fn adb_args_need_server_warm(args: &[&OsStr]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let Some(tok) = args[i].to_str() else {
            return true;
        };
        match tok {
            "-s" | "-t" | "-P" | "-L" => {
                i += 2;
                continue;
            }
            "-H" => {
                if let Some(host) = args.get(i + 1).and_then(|v| v.to_str()) {
                    let h = host.trim();
                    if !h.is_empty() && h != "localhost" && h != "127.0.0.1" && h != "::1" {
                        return false;
                    }
                }
                i += 2;
                continue;
            }
            "-a" | "-d" | "-e" | "-g" => {
                i += 1;
                continue;
            }
            "--version" | "version" | "kill-server" | "start-server" | "help" | "--help" | "-h" => {
                return false;
            }
            _ => return true,
        }
    }
    false
}

#[cfg(target_os = "windows")]
mod detached_win {
    use std::env;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const STILL_ACTIVE: u32 = 259;

    #[allow(dead_code)]
    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: *mut c_void,
        h_std_output: *mut c_void,
        h_std_error: *mut c_void,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct ProcessInformation {
        h_process: *mut c_void,
        h_thread: *mut c_void,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateProcessW(
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *mut c_void,
            lp_thread_attributes: *mut c_void,
            b_inherit_handles: i32,
            dw_creation_flags: u32,
            lp_environment: *mut c_void,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> i32;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        #[cfg(test)]
        fn CreatePipe(
            h_read_pipe: *mut *mut c_void,
            h_write_pipe: *mut *mut c_void,
            lp_pipe_attributes: *const SecurityAttributes,
            n_size: u32,
        ) -> i32;
    }

    #[cfg(test)]
    #[allow(dead_code)]
    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    fn to_wide_nul(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn quote_windows_arg(arg: &str) -> String {
        if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
            return arg.to_string();
        }
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
        for _ in 0..(backslashes * 2) {
            out.push('\\');
        }
        out.push('"');
        out
    }

    pub struct NoInheritChild {
        h_process: *mut c_void,
    }

    // SAFETY: A Win32 process handle is an opaque kernel handle safe to transfer across threads.
    unsafe impl Send for NoInheritChild {}

    impl NoInheritChild {
        /// Spawns `program` with `bInheritHandles = FALSE` and `CREATE_NO_WINDOW` so neither the
        /// child nor any detached descendant (such as `adb.exe fork-server`) can inherit parent
        /// stdout/stderr pipes (`X-P0-07`).
        pub fn spawn(program: &Path, args: &[&str]) -> Result<Self, String> {
            let is_batch = program
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd")
                });

            let (app_w, cmd_line) = if is_batch {
                let comspec = env::var_os("ComSpec")
                    .map(PathBuf::from)
                    .filter(|p| p.is_file());
                let cmd_exe_str = comspec
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "cmd.exe".to_string());
                let mut inner_parts = Vec::with_capacity(1 + args.len());
                inner_parts.push(quote_windows_arg(&program.to_string_lossy()));
                for &a in args {
                    inner_parts.push(quote_windows_arg(a));
                }
                let line = format!(
                    "{} /d /c \"{}\"",
                    quote_windows_arg(&cmd_exe_str),
                    inner_parts.join(" ")
                );
                let app = comspec.map(|p| to_wide_nul(p.as_os_str()));
                (app, line)
            } else {
                let mut parts = Vec::with_capacity(1 + args.len());
                parts.push(quote_windows_arg(&program.to_string_lossy()));
                for &a in args {
                    parts.push(quote_windows_arg(a));
                }
                let app = if program.is_file() {
                    Some(to_wide_nul(program.as_os_str()))
                } else {
                    None
                };
                (app, parts.join(" "))
            };

            let mut cmd_w: Vec<u16> = cmd_line.encode_utf16().chain(std::iter::once(0)).collect();
            let app_ptr = app_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());

            let mut si: StartupInfoW = unsafe { zeroed() };
            si.cb = size_of::<StartupInfoW>() as u32;
            let mut pi: ProcessInformation = unsafe { zeroed() };

            let ok = unsafe {
                CreateProcessW(
                    app_ptr,
                    cmd_w.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0, // bInheritHandles = FALSE
                    CREATE_NO_WINDOW,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &si,
                    &mut pi,
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                return Err(format!(
                    "Failed spawning '{} start-server': {}",
                    program.display(),
                    err
                ));
            }
            if !pi.h_thread.is_null() {
                unsafe {
                    let _ = CloseHandle(pi.h_thread);
                }
            }
            Ok(Self {
                h_process: pi.h_process,
            })
        }

        pub fn wait_until(&mut self, deadline: Instant) -> Result<Option<u32>, String> {
            loop {
                let rem_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(250) as u32;
                let rc = unsafe { WaitForSingleObject(self.h_process, rem_ms) };
                if rc == WAIT_OBJECT_0 {
                    let mut exit_code: u32 = 1;
                    let ok = unsafe { GetExitCodeProcess(self.h_process, &mut exit_code) };
                    if ok == 0 {
                        return Err(format!(
                            "GetExitCodeProcess failed: {}",
                            std::io::Error::last_os_error()
                        ));
                    }
                    if exit_code == STILL_ACTIVE {
                        continue;
                    }
                    return Ok(Some(exit_code));
                }
                if rc == WAIT_TIMEOUT {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    continue;
                }
                return Err(format!(
                    "WaitForSingleObject failed (rc={}): {}",
                    rc,
                    std::io::Error::last_os_error()
                ));
            }
        }

        pub fn terminate_and_wait(&mut self, wait_ms: u32) {
            if !self.h_process.is_null() {
                unsafe {
                    let _ = TerminateProcess(self.h_process, 1);
                    let _ = WaitForSingleObject(self.h_process, wait_ms);
                }
            }
        }
    }

    impl Drop for NoInheritChild {
        fn drop(&mut self) {
            if !self.h_process.is_null() {
                unsafe {
                    let _ = CloseHandle(self.h_process);
                }
                self.h_process = std::ptr::null_mut();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn create_inheritable_pipe() -> std::io::Result<(std::fs::File, std::fs::File)> {
        use std::os::windows::io::FromRawHandle;
        let sa = SecurityAttributes {
            n_length: size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: std::ptr::null_mut(),
            b_inherit_handle: 1,
        };
        let mut h_read: *mut c_void = std::ptr::null_mut();
        let mut h_write: *mut c_void = std::ptr::null_mut();
        let ok = unsafe { CreatePipe(&mut h_read, &mut h_write, &sa, 0) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let read_file = unsafe { std::fs::File::from_raw_handle(h_read) };
        let write_file = unsafe { std::fs::File::from_raw_handle(h_write) };
        Ok((read_file, write_file))
    }

    #[cfg(test)]
    pub(super) fn struct_sizes() -> (usize, usize) {
        (size_of::<StartupInfoW>(), size_of::<ProcessInformation>())
    }
}

fn ensure_adb_server_warm_on_port(adb_path: &Path, port: u16, wait_ms: u64) -> Result<(), String> {
    if adb_protocol_ready(
        port,
        ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
        ADB_SERVER_WARM_IO_TIMEOUT_MS,
    ) {
        return Ok(());
    }

    let lock = ADB_SERVER_WARM_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    if adb_protocol_ready(
        port,
        ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
        ADB_SERVER_WARM_IO_TIMEOUT_MS,
    ) {
        return Ok(());
    }

    let deadline = Instant::now() + Duration::from_millis(wait_ms.max(200));
    for attempt in 0..2u8 {
        #[cfg(target_os = "windows")]
        {
            // Spawn via Win32 CreateProcessW(bInheritHandles = FALSE, CREATE_NO_WINDOW) so
            // `adb.exe fork-server` NEVER inherits parent stdout/stderr pipe handles (`X-P0-07`).
            let mut child = detached_win::NoInheritChild::spawn(adb_path, &["start-server"])?;
            match child.wait_until(deadline)? {
                Some(0) => return Ok(()),
                Some(_nonzero) => {
                    if adb_protocol_ready(
                        port,
                        ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
                        ADB_SERVER_WARM_IO_TIMEOUT_MS,
                    ) {
                        return Ok(());
                    }
                    if attempt == 0 && Instant::now() + Duration::from_millis(200) < deadline {
                        thread::sleep(Duration::from_millis(150));
                        if adb_protocol_ready(
                            port,
                            ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
                            ADB_SERVER_WARM_IO_TIMEOUT_MS,
                        ) {
                            return Ok(());
                        }
                        continue;
                    }
                    return Ok(());
                }
                None => {
                    if adb_protocol_ready(
                        port,
                        ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
                        ADB_SERVER_WARM_IO_TIMEOUT_MS,
                    ) {
                        return Ok(());
                    }
                    child.terminate_and_wait(200);
                    return Err(format!(
                        "Timed out after {} ms waiting for ADB server startup (`{} start-server` on 127.0.0.1:{})",
                        wait_ms,
                        adb_path.display(),
                        port
                    ));
                }
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            // Spawn `adb start-server` WITHOUT ProcessTreeGuard and with null stdio so `adb fork-server`
            // inherits ZERO pipes and is NEVER killed by short-command process groups or timeouts (`X-P0-07`).
            let mut cmd = Command::new(adb_path);
            apply_no_window(&mut cmd);
            let mut child = cmd
                .arg("start-server")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| {
                    format!(
                        "Failed spawning '{} start-server': {}",
                        adb_path.display(),
                        e
                    )
                })?;

            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        if status.success() {
                            return Ok(());
                        }
                        if adb_protocol_ready(
                            port,
                            ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
                            ADB_SERVER_WARM_IO_TIMEOUT_MS,
                        ) {
                            return Ok(());
                        }
                        if attempt == 0 && Instant::now() + Duration::from_millis(200) < deadline {
                            thread::sleep(Duration::from_millis(150));
                            if adb_protocol_ready(
                                port,
                                ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
                                ADB_SERVER_WARM_IO_TIMEOUT_MS,
                            ) {
                                return Ok(());
                            }
                            break;
                        }
                        return Ok(());
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            if adb_protocol_ready(
                                port,
                                ADB_SERVER_WARM_PROBE_TIMEOUT_MS,
                                ADB_SERVER_WARM_IO_TIMEOUT_MS,
                            ) {
                                thread::spawn(move || {
                                    let _ = child.wait();
                                });
                                return Ok(());
                            }
                            let _ = child.kill();
                            reap_child_bounded(&mut child, 200);
                            return Err(format!(
                                "Timed out after {} ms waiting for ADB server startup (`{} start-server` on 127.0.0.1:{})",
                                wait_ms,
                                adb_path.display(),
                                port
                            ));
                        }
                        thread::sleep(Duration::from_millis(40));
                    }
                    Err(e) => {
                        return Err(format!(
                            "Failed waiting for '{} start-server': {}",
                            adb_path.display(),
                            e
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Ensures the host ADB server (`127.0.0.1:$ANDROID_ADB_SERVER_PORT`, default `5037`) is warm
/// before running short-timeout ADB commands, avoiding cold-start JobObject self-kill deadlocks
/// (`X-P0-07`). Zero overhead on the warm path when the local ADB server port is already open.
pub fn ensure_adb_server_warm(adb_path: &Path) -> Result<(), String> {
    ensure_adb_server_warm_on_port(
        adb_path,
        configured_adb_server_port(),
        ADB_SERVER_WARM_START_TIMEOUT_MS,
    )
}

pub(crate) fn run_adb_raw_timeout_os_with_limit(
    args: &[&OsStr],
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<AdbRawOutput, String> {
    let adb = resolve_adb_binary()?;
    let result = (|| {
        if adb_args_need_server_warm(args) {
            ensure_adb_server_warm(&adb.path)?;
        }
        run_process_raw_timeout(&adb.path, args, &[], timeout_ms, max_bytes)
    })();
    result.map_err(|e| {
        if !is_cached_adb_still_valid(&adb) {
            invalidate_adb_resolution_cache();
            if adb.source == "env" {
                invalid_adb_override_error(
                    cfg!(target_os = "windows"),
                    &format!(
                        "DROIDDOM_ADB binary '{}' became unavailable or invalid ({}).",
                        adb.path.display(),
                        e
                    ),
                )
            } else {
                missing_adb_error_message()
            }
        } else {
            e
        }
    })
}

pub(crate) fn run_adb_raw_timeout_with_limit(
    args: &[&str],
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<AdbRawOutput, String> {
    let os_args: Vec<&OsStr> = args.iter().copied().map(OsStr::new).collect();
    run_adb_raw_timeout_os_with_limit(&os_args, timeout_ms, max_bytes)
}

pub(crate) fn run_adb_os_timeout(args: &[&OsStr], timeout_ms: u64) -> Result<String, String> {
    let raw = run_adb_raw_timeout_os_with_limit(args, timeout_ms, DEFAULT_ADB_PIPE_LIMIT_BYTES)?;
    format_adb_text_output(raw)
}

fn format_adb_text_output(raw: AdbRawOutput) -> Result<String, String> {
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

pub fn run_adb_timeout(args: &[&str], timeout_ms: u64) -> Result<String, String> {
    let raw = run_adb_raw_timeout(args, timeout_ms)?;
    format_adb_text_output(raw)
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum MediaScanOutcome {
    Skipped,
    Refreshed,
    LegacyBroadcastRequested,
    Failed,
}

fn is_media_file_path(remote_dest: &str) -> bool {
    let lower = remote_dest.to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".webp", ".gif", ".heic", ".heif", ".mp4", ".mov", ".mkv", ".mp3",
        ".m4a", ".wav",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn parse_content_call_scan_result(output: &str) -> Option<String> {
    if let Some(idx) = output.find("content://") {
        let rest = &output[idx..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '}' | ']' | ',' | ')' | '\'' | '"'))
            .unwrap_or(rest.len());
        let uri = &rest[..end];
        if uri.len() > "content://".len() {
            return Some(uri.to_string());
        }
    }
    // Android 13–17 MediaProvider prints a lazy Parcelable placeholder for the returned Uri
    // (`Result: Bundle[{android.intent.extra.STREAM=Supplier{VAL_PARCELABLE@64+136}}]`) on success (`X-BUG-P1-24`).
    if output.contains("android.intent.extra.STREAM=Supplier{VAL_PARCELABLE@") {
        return Some("parcelable:android.intent.extra.STREAM".to_string());
    }
    None
}

fn trigger_remote_media_scan(serial: &str, remote_dest: &str) -> MediaScanOutcome {
    // Primary path for Android 10–17 (API 29–37): MediaProvider `scan_file` returns a real content:// URI (`X-BUG-P1-24`).
    let quoted_path = shell_single_quote(remote_dest);
    let call_cmd = format!(
        "content call --uri content://media --method scan_file --arg {}",
        quoted_path
    );
    if let Ok(raw) = run_adb_raw_timeout(&["-s", serial, "shell", &call_cmd], 4500) {
        let stdout = String::from_utf8_lossy(&raw.stdout);
        if raw.success && parse_content_call_scan_result(&stdout).is_some() {
            return MediaScanOutcome::Refreshed;
        }
    }

    // Fallback for legacy/OEM environments where `content call` fails: never falsely claim
    // "MediaScanner refreshed" because Android 10+ implicit MEDIA_SCANNER_SCAN_FILE exits 0 even
    // when zero receivers handled it.
    let uri_arg = shell_single_quote(&format!("file://{}", remote_dest));
    let broadcast_cmd = format!(
        "am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d {}",
        uri_arg
    );
    match run_adb_raw_timeout(&["-s", serial, "shell", &broadcast_cmd], 4000) {
        Ok(raw) if raw.success => {
            let stdout = String::from_utf8_lossy(&raw.stdout);
            let lower = stdout.to_ascii_lowercase();
            if lower.contains("broadcast completed") && !lower.contains("error") {
                MediaScanOutcome::LegacyBroadcastRequested
            } else {
                MediaScanOutcome::Failed
            }
        }
        _ => MediaScanOutcome::Failed,
    }
}

fn format_media_scan_badge(outcome: &MediaScanOutcome) -> &'static str {
    match outcome {
        MediaScanOutcome::Skipped => "",
        MediaScanOutcome::Refreshed => " [MediaScanner refreshed]",
        MediaScanOutcome::LegacyBroadcastRequested => " [MediaScanner requested (legacy fallback)]",
        MediaScanOutcome::Failed => " [MediaScanner scan failed]",
    }
}

pub fn file_push_ex(
    serial_opt: Option<&str>,
    local_path: &str,
    remote_opt: Option<&str>,
    trigger_media_scan: bool,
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

    let scan_outcome = if trigger_media_scan && is_media_file_path(&remote_dest) {
        trigger_remote_media_scan(&serial, &remote_dest)
    } else {
        MediaScanOutcome::Skipped
    };

    Ok(format!(
        "Pushed -> {}{} ({})",
        remote_dest,
        format_media_scan_badge(&scan_outcome),
        out.lines().last().unwrap_or("OK")
    ))
}

pub fn file_push(
    serial_opt: Option<&str>,
    local_path: &str,
    remote_opt: Option<&str>,
) -> Result<String, String> {
    file_push_ex(serial_opt, local_path, remote_opt, true)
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

fn strip_line_terminator(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn parse_and_validate_canonical_rm_path(
    raw_path: &str,
    resolver_stdout: &str,
) -> Result<(String, bool), String> {
    let mut is_symlink = false;
    let mut blocked = false;
    let mut resolved_lines = Vec::new();
    for raw_line in resolver_stdout.split('\n') {
        // Strip ONLY `\r`/`\n` line terminators — NEVER `.trim()` so trailing spaces in directory
        // names are preserved verbatim and cannot redirect `rm -rf` onto a sibling (`X-P0-05`).
        let line = strip_line_terminator(raw_line);
        if line.is_empty() {
            continue;
        }
        if line == "__DROIDDOM_SYMLINK__" {
            is_symlink = true;
            continue;
        }
        if line == "__DROIDDOM_REMOVED__" {
            continue;
        }
        if line == "__DROIDDOM_BLOCKED__" {
            blocked = true;
            continue;
        }
        if line == "__DROIDDOM_RM_FAILED__" {
            return Err(format!("Failed removing remote path '{}'", raw_path));
        }
        if line == "__DROIDDOM_NOT_FOUND__" {
            return Err(format!(
                "Refusing `file rm`: remote path '{}' does not exist on device",
                raw_path
            ));
        }
        if line == "__DROIDDOM_NO_CANON__" {
            return Err(format!(
                "Refusing `file rm` on '{}': device lacks both `realpath` and `readlink` to verify canonical path",
                raw_path
            ));
        }
        resolved_lines.push(line);
    }
    if blocked {
        let target = resolved_lines.first().copied().unwrap_or("<protected>");
        return Err(format!(
            "Refusing `file rm` on protected directory '{}' (canonical target resolved to '{}')",
            raw_path, target
        ));
    }
    if resolved_lines.len() != 1 {
        return Err(format!(
            "Refusing `file rm` on '{}': ambiguous canonical path resolution ({:?})",
            raw_path, resolved_lines
        ));
    }
    let canonical = resolved_lines[0];
    validate_safe_rm_path(canonical).map_err(|e| {
        format!(
            "{} (canonical target of '{}' resolved to '{}')",
            e, raw_path, canonical
        )
    })?;
    Ok((canonical.to_string(), is_symlink))
}

fn build_atomic_file_rm_script(normalized_path: &str) -> String {
    // Single atomic remote shell script: symlink check + canonical `realpath` verification +
    // blocked exact/prefix checks + `rm -f` (symlink) / `rm -rf` (non-symlink), eliminating
    // cross-RPC symlink-swap races (`X-P0-05`).
    const BLOCKED_CASE_BRANCHES: &str = "\
        /|/sdcard|/storage|/storage/emulated|/storage/emulated/0|/storage/self|/storage/self/primary|\
        /mnt|/mnt/*|/data|/data/local|/data/local/tmp|\
        /system|/system/*|/vendor|/vendor/*|/product|/product/*|/system_ext|/system_ext/*|\
        /odm|/odm/*|/apex|/apex/*|/proc|/proc/*|/sys|/sys/*|/dev|/dev/*|/etc|/etc/*|\
        /bin|/bin/*|/sbin|/sbin/*|/root|/root/*|/cache|/cache/*|/oem|/oem/*|\
        /metadata|/metadata/*|/efs|/efs/*|/persist|/persist/*";
    let quoted = shell_single_quote(normalized_path);
    format!(
        "p={q}; \
         if [ -L \"$p\" ]; then \
             if command -v realpath >/dev/null 2>&1; then c=\"$(realpath \"$p\" 2>/dev/null || true)\"; \
             elif command -v readlink >/dev/null 2>&1; then c=\"$(readlink -f \"$p\" 2>/dev/null || true)\"; \
             else printf '__DROIDDOM_NO_CANON__\\n'; exit 0; fi; \
             if [ -n \"$c\" ]; then \
                 case \"$c\" in \
                     {blocked}) printf '__DROIDDOM_BLOCKED__\\n%s\\n' \"$c\"; exit 0 ;; \
                     /data/local/tmp/*) ;; \
                     /data/*) printf '__DROIDDOM_BLOCKED__\\n%s\\n' \"$c\"; exit 0 ;; \
                 esac; \
             fi; \
             rm -f -- \"$p\" || {{ printf '__DROIDDOM_RM_FAILED__\\n'; exit 1; }}; \
             printf '__DROIDDOM_SYMLINK__\\n%s\\n' \"${{c:-$p}}\"; \
         elif [ -e \"$p\" ]; then \
             if command -v realpath >/dev/null 2>&1; then c=\"$(realpath \"$p\" 2>/dev/null || true)\"; \
             elif command -v readlink >/dev/null 2>&1; then c=\"$(readlink -f \"$p\" 2>/dev/null || true)\"; \
             else printf '__DROIDDOM_NO_CANON__\\n'; exit 0; fi; \
             if [ -z \"$c\" ]; then printf '__DROIDDOM_NO_CANON__\\n'; exit 0; fi; \
             case \"$c\" in \
                 {blocked}) printf '__DROIDDOM_BLOCKED__\\n%s\\n' \"$c\"; exit 0 ;; \
                 /data/local/tmp/*) ;; \
                 /data/*) printf '__DROIDDOM_BLOCKED__\\n%s\\n' \"$c\"; exit 0 ;; \
             esac; \
             if [ -L \"$p\" ] || [ -L \"$c\" ]; then \
                 rm -f -- \"$p\" || {{ printf '__DROIDDOM_RM_FAILED__\\n'; exit 1; }}; \
                 printf '__DROIDDOM_SYMLINK__\\n%s\\n' \"$c\"; \
             else \
                 rm -rf -- \"$c\" || {{ printf '__DROIDDOM_RM_FAILED__\\n'; exit 1; }}; \
                 printf '__DROIDDOM_REMOVED__\\n%s\\n' \"$c\"; \
             fi; \
         else \
             printf '__DROIDDOM_NOT_FOUND__\\n'; \
         fi",
        q = quoted,
        blocked = BLOCKED_CASE_BRANCHES
    )
}

pub fn file_rm(serial_opt: Option<&str>, remote_path: &str) -> Result<String, String> {
    let normalized = normalize_and_validate_safe_rm_path(remote_path)?;
    let serial = resolve_serial(serial_opt)?;
    let rm_script = build_atomic_file_rm_script(&normalized);
    let raw = run_adb_raw_timeout(&["-s", &serial, "shell", &rm_script], 6000).map_err(|e| {
        format!(
            "Failed executing atomic device remove for '{}': {}",
            remote_path, e
        )
    })?;
    let stdout = std::str::from_utf8(&raw.stdout)
        .map_err(|e| format!("Non-UTF-8 output while removing '{}': {}", remote_path, e))?;
    let parsed = parse_and_validate_canonical_rm_path(&normalized, stdout);
    if !raw.success {
        let stderr = String::from_utf8_lossy(&raw.stderr).trim().to_string();
        return match parsed {
            Err(e) if !stderr.is_empty() => Err(format!("{} ({})", e, stderr)),
            Err(e) => Err(e),
            Ok(_) => Err(if stderr.is_empty() {
                format!("Failed removing remote path '{}'", remote_path)
            } else {
                format!("Failed removing remote path '{}': {}", remote_path, stderr)
            }),
        };
    }
    let (canonical, is_symlink) = parsed?;
    if is_symlink {
        Ok(format!(
            "Unlinked symlink {} (target: {})",
            normalized, canonical
        ))
    } else {
        Ok(format!("Removed {} (canonical: {})", normalized, canonical))
    }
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

/// Switches `adbd` on `serial` back to USB-only mode (`adb -s <serial> usb`), closing the on-device TCP/IP listener.
pub fn wifi_disable_device_tcpip(serial: &str) -> Result<String, String> {
    let trimmed = serial.trim();
    validate_serial(trimmed)?;
    let out = run_adb_timeout(&["-s", trimmed, "usb"], 6000)?;
    check_adb_wifi_output("usb", &out)?;
    if is_wireless_serial(trimmed) {
        let _ = run_adb_timeout(&["disconnect", trimmed], 4000);
    }
    if out.trim().is_empty() {
        Ok(format!(
            "Switched device {} adbd back to USB-only mode (TCP/IP listener disabled)",
            trimmed
        ))
    } else {
        Ok(format!(
            "Disabled device TCP/IP listener on {} -> {}",
            trimmed,
            out.trim()
        ))
    }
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
    let connect_res: Result<String, String> = (|| {
        let conn = run_adb_timeout(&["connect", &target], 8000)?;
        check_adb_wifi_output("connect", &conn)?;
        wait_for_target_online(&target, 6, 350)?;
        Ok(conn)
    })();
    match connect_res {
        Ok(conn) => Ok(format!(
            "Wi-Fi ADB ready & online at {} -> {}",
            target, conn
        )),
        Err(err) => {
            let _ = run_adb_timeout(&["disconnect", &target], 3000);
            let rollback_note = match wifi_disable_device_tcpip(&serial) {
                Ok(_) => format!(
                    "Rolled back device {} to USB-only mode (`adb -s {} usb`) so TCP port {} is not left exposed.",
                    serial, serial, port
                ),
                Err(rb_err) => format!(
                    "WARNING: automatic rollback `adb -s {} usb` failed ({}); run `adb -s {} usb` manually to close TCP port {} on the device.",
                    serial, rb_err, serial, port
                ),
            };
            Err(format!("{} | {}", err, rollback_note))
        }
    }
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

        // Critical root/system/storage paths + `.`/`..` segments (`P1-34`)
        for dangerous in [
            "/",
            "///",
            "/sdcard",
            "/sdcard/",
            "/sdcard/.",
            "/sdcard/./",
            "/sdcard/./Download/x",
            "/storage",
            "/storage/",
            "/storage/emulated/0",
            "/storage/emulated/0/",
            "/data",
            "/data/local/tmp",
            "/data/local/tmp/.",
            "/system",
            "/system/./bin",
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

        // Canonical on-device path validation rejects symlink escapes into protected roots (`P1-34`)
        assert_eq!(
            parse_and_validate_canonical_rm_path(
                "/sdcard/Download/report.pdf",
                "/storage/emulated/0/Download/report.pdf\n"
            )
            .unwrap(),
            ("/storage/emulated/0/Download/report.pdf".to_string(), false)
        );
        assert_eq!(
            parse_and_validate_canonical_rm_path(
                "/data/local/tmp/link_safe",
                "__DROIDDOM_SYMLINK__\n/data/local/tmp/target.txt\n"
            )
            .unwrap(),
            ("/data/local/tmp/target.txt".to_string(), true)
        );
        for bad_canon in [
            "__DROIDDOM_SYMLINK__\n/storage/emulated/0\n",
            "__DROIDDOM_SYMLINK__\n/system/bin/sh\n",
            "/sdcard\n",
            "__DROIDDOM_NOT_FOUND__\n",
            "__DROIDDOM_NO_CANON__\n",
            "",
        ] {
            assert!(
                parse_and_validate_canonical_rm_path("/data/local/tmp/evil", bad_canon).is_err(),
                "expected canonical output {:?} to be rejected",
                bad_canon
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
        let mut cmd = Command::new("droiddom-test-probe");
        apply_no_window(&mut cmd);
        assert_eq!(cmd.get_program(), "droiddom-test-probe");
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

    fn create_fake_adb(dir: &Path, is_windows: bool, with_dlls: bool) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let adb_path = dir.join(if is_windows { "adb.exe" } else { "adb" });
        fs::write(&adb_path, b"fake-adb").unwrap();
        #[cfg(unix)]
        if !is_windows {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        if is_windows && with_dlls {
            fs::write(dir.join("AdbWinApi.dll"), b"dll1").unwrap();
            fs::write(dir.join("AdbWinUsbApi.dll"), b"dll2").unwrap();
        }
        adb_path
    }

    #[test]
    fn test_adb_four_tier_resolution_priority_order() {
        for is_windows in [false, true] {
            let root = TempDirGuard::create("droiddom_tier_test").unwrap();
            let env_adb = create_fake_adb(&root.path().join("tier1_env"), is_windows, true);
            let path_dir = root.path().join("tier2a_path");
            let path_adb = create_fake_adb(&path_dir, is_windows, true);
            let sdk_dir = root.path().join("tier2b_sdk").join("platform-tools");
            let sdk_adb = create_fake_adb(&sdk_dir, is_windows, true);
            let exe_dir = root.path().join("tier3_exe");
            let bundled_direct = create_fake_adb(&exe_dir, is_windows, true);
            let bundled_nested = create_fake_adb(&exe_dir.join("platform-tools"), is_windows, true);
            let managed_dir = root.path().join("tier4_managed");
            let managed_adb = create_fake_adb(&managed_dir, is_windows, true);

            // Tier 1: DROIDDOM_ADB wins over everything else
            let mut ctx = AdbSearchContext {
                is_windows,
                cwd: None,
                env_adb: Some(env_adb.to_string_lossy().into_owned()),
                path_dirs: vec![exe_dir.clone(), path_dir.clone()],
                sdk_candidates: vec![sdk_adb.clone()],
                exe_dir: Some(exe_dir.clone()),
                managed_dir: managed_dir.clone(),
            };
            let res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(res.source, "env");
            assert_eq!(res.path, env_adb);

            // Relative DROIDDOM_ADB override is absolutized BEFORE validation & return (`P1-02`)
            ctx.cwd = Some(root.path().join("tier1_env"));
            ctx.env_adb = Some(if is_windows { "adb.exe" } else { "adb" }.to_string());
            let rel_res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(rel_res.source, "env");
            assert!(rel_res.path.is_absolute(), "path={:?}", rel_res.path);
            assert!(paths_refer_to_same_entry(&rel_res.path, &env_adb));
            ctx.cwd = None;

            // Invalid DROIDDOM_ADB must fail fast with `[INVALID_ADB_OVERRIDE]` and OS-specific unset hint (`P0-06`)
            ctx.env_adb = Some(
                root.path()
                    .join("missing_override")
                    .join("adb")
                    .to_string_lossy()
                    .into_owned(),
            );
            let env_err = resolve_adb_with_context(&ctx).unwrap_err();
            assert!(is_invalid_adb_override_err(&env_err), "err={}", env_err);
            assert!(env_err.contains("DROIDDOM_ADB"), "err={}", env_err);
            assert!(env_err.contains("does not exist"), "err={}", env_err);
            if is_windows {
                assert!(env_err.contains("Remove-Item Env:DROIDDOM_ADB"));
            } else {
                assert!(env_err.contains("unset DROIDDOM_ADB"));
            }

            // Tier 2a: System PATH wins even when our bundled exe_dir appears earlier in PATH
            ctx.env_adb = None;
            let res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(res.source, "path");
            assert_eq!(res.path, path_adb);

            // Relative PATH entry is resolved to an absolute path (`P1-02`)
            ctx.cwd = Some(root.path().to_path_buf());
            ctx.path_dirs = vec![PathBuf::from("tier2a_path")];
            let rel_path_res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(rel_path_res.source, "path");
            assert!(rel_path_res.path.is_absolute());
            assert!(paths_refer_to_same_entry(&rel_path_res.path, &path_adb));
            ctx.cwd = None;

            // Tier 2b: SDK scan wins over bundled_sibling (even when exe_dir is in PATH!)
            ctx.path_dirs = vec![exe_dir.clone()];
            let res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(res.source, "sdk_scan");
            assert_eq!(res.path, sdk_adb);

            // Tier 3 (direct sibling): when only exe_dir is in PATH and no SDK exists,
            // accurately reports `bundled_sibling` (not `path`)
            ctx.sdk_candidates.clear();
            let res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(res.source, "bundled_sibling");
            assert_eq!(res.path, bundled_direct);

            // Tier 3 (nested `<exe_dir>/platform-tools/adb`)
            fs::remove_file(&bundled_direct).unwrap();
            let res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(res.source, "bundled_sibling");
            assert_eq!(res.path, bundled_nested);

            // Tier 4: versioned managed cache via `current.txt` takes precedence over legacy direct layout (`P1-01`)
            fs::remove_file(&bundled_nested).unwrap();
            let ver_adb = create_fake_adb(
                &managed_dir.join("versions").join("v-test01"),
                is_windows,
                true,
            );
            fs::write(managed_dir.join("current.txt"), "v-test01\n").unwrap();
            let res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(res.source, "cached_download");
            assert_eq!(res.path, ver_adb);

            // Removing versioned pointer falls back cleanly to legacy direct managed layout
            fs::remove_file(managed_dir.join("current.txt")).unwrap();
            let res = resolve_adb_with_context(&ctx).unwrap();
            assert_eq!(res.source, "cached_download");
            assert_eq!(res.path, managed_adb);

            // All 4 tiers miss -> actionable error mentioning setup-adb, doctor --fix, Platform-Tools, DROIDDOM_ADB
            fs::remove_file(&managed_adb).unwrap();
            let err = resolve_adb_with_context(&ctx).unwrap_err();
            assert!(!is_invalid_adb_override_err(&err));
            assert!(err.contains("droiddom setup-adb"), "err={}", err);
            assert!(err.contains("droiddom doctor --fix"), "err={}", err);
            assert!(err.contains("Android Platform-Tools"), "err={}", err);
            assert!(err.contains("DROIDDOM_ADB"), "err={}", err);
        }
    }

    #[test]
    fn test_windows_adb_sibling_dll_validation_and_fallthrough_diagnostics() {
        let root = TempDirGuard::create("droiddom_win_dll_test").unwrap();

        // Bundled sibling missing both DLLs -> skipped in favor of valid cached_download
        let exe_dir = root.path().join("exe_no_dlls");
        let _broken_bundled = create_fake_adb(&exe_dir, true, false);
        let managed_dir = root.path().join("managed_valid");
        let managed_adb = create_fake_adb(&managed_dir, true, true);

        let mut ctx = AdbSearchContext {
            is_windows: true,
            cwd: None,
            env_adb: None,
            path_dirs: vec![exe_dir.clone()],
            sdk_candidates: Vec::new(),
            exe_dir: Some(exe_dir.clone()),
            managed_dir: managed_dir.clone(),
        };
        let res = resolve_adb_with_context(&ctx).unwrap();
        assert_eq!(res.source, "cached_download");
        assert_eq!(res.path, managed_adb);

        // Bundled sibling with ONLY AdbWinApi.dll (missing AdbWinUsbApi.dll) -> still rejected
        fs::write(exe_dir.join("AdbWinApi.dll"), b"dll1").unwrap();
        let res = resolve_adb_with_context(&ctx).unwrap();
        assert_eq!(res.source, "cached_download");

        // Managed cache missing one DLL -> all tiers fail with skipped-candidate diagnostics
        fs::remove_file(managed_dir.join("AdbWinUsbApi.dll")).unwrap();
        let all_fail_err = resolve_adb_with_context(&ctx).unwrap_err();
        assert!(all_fail_err.contains("Skipped broken candidate"));

        // Adding second DLL makes bundled_sibling valid
        fs::write(exe_dir.join("AdbWinUsbApi.dll"), b"dll2").unwrap();
        let res = resolve_adb_with_context(&ctx).unwrap();
        assert_eq!(res.source, "bundled_sibling");

        // Loose `bin`/`shims`/`links` folders without DLLs and without `adb.shim` are REJECTED (no loose bypass!)
        let loose_bin_adb = create_fake_adb(&root.path().join("random").join("bin"), true, false);
        let loose_shims_adb =
            create_fake_adb(&root.path().join("scoop").join("shims"), true, false);
        let broken_sdk_adb =
            create_fake_adb(&root.path().join("sdk").join("platform-tools"), true, false);
        ctx.sdk_candidates = vec![
            broken_sdk_adb.clone(),
            loose_bin_adb.clone(),
            loose_shims_adb.clone(),
        ];
        let no_probe: Option<&AdbProbeFn> = None;
        let (res, diags) = resolve_adb_with_context_and_probe(&ctx, no_probe).unwrap();
        assert_eq!(res.source, "bundled_sibling");
        assert_eq!(
            diags.len(),
            3,
            "expected 3 skipped diagnostics: {:?}",
            diags
        );

        // With a real `adb.shim` marker, Scoop shim IS accepted structurally
        fs::write(
            root.path().join("scoop").join("shims").join("adb.shim"),
            b"path = ...",
        )
        .unwrap();
        let res = resolve_adb_with_context(&ctx).unwrap();
        assert_eq!(res.source, "sdk_scan");
        assert_eq!(res.path, loose_shims_adb);

        // Live probe fallthrough (`P1-03`): if PATH candidate fails `adb --version`, fall through to SDK/bundled and record diagnostic!
        let bad_path_dir = root.path().join("broken_path");
        let bad_path_adb = create_fake_adb(&bad_path_dir, true, true);
        ctx.path_dirs = vec![bad_path_dir];
        let probe = |p: &Path| -> Result<String, String> {
            if paths_refer_to_same_entry(p, &bad_path_adb) {
                Err("exit status 127".into())
            } else {
                Ok("Android Debug Bridge version 1.0.41".into())
            }
        };
        let (res, diags) = resolve_adb_with_context_and_probe(&ctx, Some(&probe)).unwrap();
        assert_eq!(res.source, "sdk_scan");
        assert!(
            diags.iter().any(|d| d.contains("broken_path")),
            "expected broken_path diagnostic, got {:?}",
            diags
        );

        // DROIDDOM_ADB pointing to platform-tools/adb.exe without DLLs produces explicit `[INVALID_ADB_OVERRIDE]` DLL error
        ctx.env_adb = Some(broken_sdk_adb.to_string_lossy().into_owned());
        let err = resolve_adb_with_context(&ctx).unwrap_err();
        assert!(is_invalid_adb_override_err(&err), "err={}", err);
        assert!(err.contains("AdbWinApi.dll"), "err={}", err);
        assert!(err.contains("AdbWinUsbApi.dll"), "err={}", err);
    }

    fn build_minimal_test_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, data, is_unix_symlink) in entries {
            let local_off = out.len() as u32;
            let name_bytes = name.as_bytes();
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // store
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // crc
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            let version_made_by: u16 = (3u16 << 8) | 20; // Unix
            central.extend_from_slice(&version_made_by.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            let mode: u32 = if is_unix_symlink { 0o120777 } else { 0o100755 };
            central.extend_from_slice(&(mode << 16).to_le_bytes());
            central.extend_from_slice(&local_off.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);

        // End of Central Directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn test_managed_adb_url_https_sha256_local_zip_and_zipslip_guards() {
        assert_eq!(
            default_managed_adb_url_for_os("windows"),
            OFFICIAL_ADB_ZIP_WINDOWS
        );
        assert_eq!(
            default_managed_adb_url_for_os("macos"),
            OFFICIAL_ADB_ZIP_MACOS
        );
        assert_eq!(
            default_managed_adb_url_for_os("linux"),
            OFFICIAL_ADB_ZIP_LINUX
        );

        // Valid HTTPS mirrors including signed query-bearing URLs (`?token=...&sig=...`) (`P1-04`)
        assert_eq!(
            resolve_managed_adb_source(
                Some("https://mirror.example.com/platform-tools.zip?token=abc123&sig=deadbeef"),
                Some("https://env.example.com/env.zip"),
                OFFICIAL_ADB_ZIP_LINUX,
                false,
            )
            .unwrap(),
            ManagedAdbSource::RemoteUrl(
                "https://mirror.example.com/platform-tools.zip?token=abc123&sig=deadbeef".into()
            )
        );
        assert_eq!(
            resolve_managed_adb_source(
                None,
                Some("https://mirrors.tuna.tsinghua.edu.cn/android/repository/platform-tools-latest-linux.zip"),
                OFFICIAL_ADB_ZIP_LINUX,
                false,
            )
            .unwrap(),
            ManagedAdbSource::RemoteUrl(
                "https://mirrors.tuna.tsinghua.edu.cn/android/repository/platform-tools-latest-linux.zip"
                    .into()
            )
        );
        assert_eq!(
            resolve_managed_adb_source(None, Some("   "), OFFICIAL_ADB_ZIP_WINDOWS, false).unwrap(),
            ManagedAdbSource::RemoteUrl(OFFICIAL_ADB_ZIP_WINDOWS.into())
        );

        // Plaintext HTTP rejected by default (`P0-04`), permitted only with explicit allow_insecure_http=true
        let http_err = validate_adb_download_url("http://127.0.0.1:8080/platform-tools.zip", false)
            .unwrap_err();
        assert!(http_err.contains("insecure"), "err={}", http_err);
        assert_eq!(
            validate_adb_download_url("http://127.0.0.1:8080/platform-tools.zip", true).unwrap(),
            "http://127.0.0.1:8080/platform-tools.zip"
        );

        // Local existing `.zip` file path accepted WITHOUT requiring allow_insecure_http (`P0-04`, `P1-04`)
        let stage = TempDirGuard::create("droiddom_local_zip_test").unwrap();
        let local_zip = stage.path().join("platform-tools.zip");
        let good_zip_bytes = build_minimal_test_zip(&[("platform-tools/adb", b"binary", false)]);
        fs::write(&local_zip, &good_zip_bytes).unwrap();
        let local_src = resolve_managed_adb_source(
            Some(local_zip.to_str().unwrap()),
            None,
            OFFICIAL_ADB_ZIP_LINUX,
            false,
        )
        .unwrap();
        assert!(matches!(local_src, ManagedAdbSource::LocalArchive(_)));

        // SHA-256 verification match & loud mismatch showing expected vs actual (`P0-04`)
        let expected_digest = sha256_hex(&good_zip_bytes);
        let (actual_digest, _) =
            verify_archive_sha256(&local_zip, Some(&expected_digest), "local.zip").unwrap();
        assert_eq!(actual_digest, expected_digest);

        let wrong_digest = "0".repeat(64);
        let mismatch_err =
            verify_archive_sha256(&local_zip, Some(&wrong_digest), "local.zip").unwrap_err();
        assert!(mismatch_err.contains(&wrong_digest), "err={}", mismatch_err);
        assert!(
            mismatch_err.contains(&expected_digest),
            "err={}",
            mismatch_err
        );
        assert!(normalize_expected_sha256("not-a-digest").is_err());
        assert_eq!(
            normalize_expected_sha256(&format!("sha256:{}", expected_digest.to_uppercase()))
                .unwrap(),
            expected_digest
        );

        // ZIP central-directory zip-slip & symlink pre-validation (`P2-01`)
        assert!(validate_zip_archive_entries(&good_zip_bytes).is_ok());
        let slip_zip = build_minimal_test_zip(&[("../evil.exe", b"x", false)]);
        assert!(validate_zip_archive_entries(&slip_zip).is_err());
        let abs_zip = build_minimal_test_zip(&[("/etc/passwd", b"x", false)]);
        assert!(validate_zip_archive_entries(&abs_zip).is_err());
        let drive_zip = build_minimal_test_zip(&[(r"C:\Windows\evil.dll", b"x", false)]);
        assert!(validate_zip_archive_entries(&drive_zip).is_err());
        let symlink_zip = build_minimal_test_zip(&[("platform-tools/adb", b"/bin/sh", true)]);
        assert!(validate_zip_archive_entries(&symlink_zip).is_err());

        for invalid in [
            "",
            "   ",
            "-o",
            "--config=evil",
            "ftp://example.com/platform-tools.zip",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            "https:///missing-host.zip",
            "https://.bad-host/a.zip",
            "https://-bad-host/a.zip",
            "https://example.com/with space.zip",
            "https://example.com/a.zip\ncurl evil",
            "https://example.com/a.zip\r\n",
            "https://example.com/a.zip\t",
            "https://example.com/a.zip;rm -rf /",
            "https://example.com/a.zip|sh",
            "https://example.com/$(whoami)/a.zip",
            "https://example.com/`id`/a.zip",
            "https://example.com/a'b.zip",
            "https://example.com/a\"b.zip",
            "https://example.com/a>b.zip",
            "https://example.com/a<b.zip",
            "https://example.com/a\\b.zip",
            "https://example.com/a*.zip",
        ] {
            assert!(
                validate_adb_download_url(invalid, false).is_err(),
                "expected URL '{}' to be rejected",
                invalid
            );
        }
    }

    #[test]
    fn test_wifi_disable_device_tcpip_validates_serial() {
        assert!(wifi_disable_device_tcpip("").is_err());
        assert!(wifi_disable_device_tcpip("-bad").is_err());
        assert!(wifi_disable_device_tcpip("dev;reboot").is_err());
    }

    #[test]
    fn test_subprocess_timeout_bounds_pipe_drain_and_kills_descendant() {
        let t0 = Instant::now();
        #[cfg(target_os = "windows")]
        let res = run_process_raw_timeout(
            Path::new("cmd.exe"),
            &[OsStr::new("/C"), OsStr::new("ping -n 20 127.0.0.1 >nul")],
            &[],
            450,
            4096,
        );
        #[cfg(not(target_os = "windows"))]
        let res = run_process_raw_timeout(
            Path::new("sh"),
            &[
                OsStr::new("-c"),
                // Spawn sleeping background child inheriting stdout, then exit shell immediately!
                OsStr::new("(sleep 15) &"),
            ],
            &[],
            450,
            4096,
        );
        let err = res.err().expect("subprocess timeout must return Err");
        assert!(err.contains("timed out"), "err={}", err);
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "timeout took too long: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn test_adb_version_parser_sdk_scan_paths_and_metadata() {
        let multi = "\
Android Debug Bridge version 1.0.41
Version 35.0.2-12147458
Installed as /usr/local/bin/adb
Running on Linux 6.8.0
";
        assert_eq!(
            parse_adb_version_output(multi).unwrap(),
            "Android Debug Bridge version 1.0.41 (Version 35.0.2-12147458)"
        );
        assert_eq!(
            parse_adb_version_output("Android Debug Bridge version 1.0.41\n").unwrap(),
            "Android Debug Bridge version 1.0.41"
        );
        assert!(parse_adb_version_output("   \n\t ").is_none());
        // Must reject arbitrary nonempty stdout lacking `"Android Debug Bridge version"` (`P0-04`)
        assert!(parse_adb_version_output("hello world\nVersion 1.0\n").is_none());
        assert!(parse_adb_version_output("pwned").is_none());

        let win_sdk = collect_sdk_scan_candidates(
            "windows",
            Some(Path::new(r"D:\SdkHome")),
            Some(Path::new(r"D:\SdkRoot")),
            Some(Path::new(r"C:\Users\dev\AppData\Local")),
            Some(Path::new(r"C:\Users\dev")),
            None,
        );
        assert_eq!(win_sdk.len(), 8);
        assert!(win_sdk[0].ends_with(Path::new("platform-tools").join("adb.exe")));
        assert!(
            win_sdk
                .iter()
                .any(|p| p == Path::new(r"C:\Program Files\platform-tools\adb.exe"))
        );
        assert!(
            win_sdk
                .iter()
                .any(|p| p == Path::new(r"C:\Android\platform-tools\adb.exe"))
        );
        assert!(
            win_sdk
                .iter()
                .any(|p| p == Path::new(r"C:\ProgramData\chocolatey\bin\adb.exe"))
        );

        let mac_sdk = collect_sdk_scan_candidates(
            "macos",
            None,
            None,
            None,
            None,
            Some(Path::new("/Users/dev")),
        );
        assert_eq!(
            mac_sdk,
            vec![
                Path::new("/Users/dev")
                    .join("Library")
                    .join("Android")
                    .join("sdk")
                    .join("platform-tools")
                    .join("adb"),
                PathBuf::from("/opt/homebrew/bin/adb"),
                PathBuf::from("/usr/local/bin/adb"),
            ]
        );

        let linux_sdk = collect_sdk_scan_candidates(
            "linux",
            None,
            None,
            None,
            None,
            Some(Path::new("/home/dev")),
        );
        assert_eq!(
            linux_sdk,
            vec![
                Path::new("/home/dev")
                    .join("Android")
                    .join("Sdk")
                    .join("platform-tools")
                    .join("adb"),
                PathBuf::from("/usr/bin/adb"),
                PathBuf::from("/usr/local/bin/adb"),
            ]
        );

        assert_eq!(
            managed_adb_dir().file_name().and_then(|n| n.to_str()),
            Some("platform-tools")
        );

        invalidate_adb_resolution_cache();

        let serialized = serde_json::to_value(AdbResolution {
            path: PathBuf::from("/usr/bin/adb"),
            source: "path".to_string(),
        })
        .unwrap();
        assert_eq!(serialized["path"], "/usr/bin/adb");
        assert_eq!(serialized["source"], "path");
    }

    #[test]
    fn test_x_p0_05_safe_rm_trailing_slash_trailing_space_and_expanded_prefixes() {
        // Trailing slash stripped before passing to remote `[ -L ]` / `rm` (prevents symlink dereference!)
        let norm_link = normalize_and_validate_safe_rm_path("/sdcard/Download/dir_link/").unwrap();
        assert_eq!(norm_link, "/sdcard/Download/dir_link");
        let script = build_atomic_file_rm_script(&norm_link);
        assert!(script.contains("p='/sdcard/Download/dir_link'"));
        assert!(!script.contains("p='/sdcard/Download/dir_link/'"));
        assert!(script.contains("[ -L \"$p\" ]"));
        assert!(script.contains("realpath"));
        assert!(script.contains("rm -f -- \"$p\""));
        assert!(script.contains("rm -rf -- \"$c\""));

        // Trailing-space directory name preserved verbatim (never truncated to sibling `foo`!)
        let norm_space = normalize_and_validate_safe_rm_path("/sdcard/Download/foo /").unwrap();
        assert_eq!(norm_space, "/sdcard/Download/foo ");
        let (canon, is_link) = parse_and_validate_canonical_rm_path(
            &norm_space,
            "__DROIDDOM_REMOVED__\r\n/storage/emulated/0/Download/foo \r\n",
        )
        .unwrap();
        assert_eq!(canon, "/storage/emulated/0/Download/foo ");
        assert!(!is_link);

        // Atomic remote blocked marker rejected cleanly
        let blocked_err = parse_and_validate_canonical_rm_path(
            "/sdcard/Download/sneaky_link",
            "__DROIDDOM_BLOCKED__\n/efs/imei\n",
        )
        .unwrap_err();
        assert!(blocked_err.contains("protected"), "err={}", blocked_err);

        // Expanded BLOCKED_PREFIXES including /efs/, /persist/, /metadata/, /oem/, /cache/, /root/, /bin/, /sbin/, /mnt/, and /data/* (except /data/local/tmp/*)
        for blocked in [
            "/efs/",
            "/efs/imei",
            "/persist/sensors/cal",
            "/metadata/ota/state",
            "/oem/app/foo",
            "/cache/recovery/log",
            "/root/.profile",
            "/bin/sh",
            "/sbin/su",
            "/mnt/vendor/persist",
            "/mnt/sdcard/Download/a",
            "/data/data/com.example.app",
            "/data/system/users/0",
            "/data/local/other",
            "/data/local/tmp2/file",
            "/data/local/tmp/",
            "/sdcard///",
        ] {
            assert!(
                validate_safe_rm_path(blocked).is_err(),
                "expected '{}' to be blocked",
                blocked
            );
        }

        // `/data/local/tmp/...` remains explicitly permitted under `/data/`
        assert_eq!(
            normalize_and_validate_safe_rm_path("/data/local/tmp/droiddom_dir///").unwrap(),
            "/data/local/tmp/droiddom_dir"
        );
    }

    #[test]
    fn test_x_p0_07_warm_server_bypass_arg_filter_and_job_object_flags() {
        assert_eq!(adb_server_port_from_str(None), 5037);
        assert_eq!(adb_server_port_from_str(Some("5038")), 5038);
        assert_eq!(adb_server_port_from_str(Some(" 5042 ")), 5042);
        assert_eq!(adb_server_port_from_str(Some("0")), 5037);
        assert_eq!(adb_server_port_from_str(Some("invalid")), 5037);

        fn to_os<'a>(v: &[&'a str]) -> Vec<&'a OsStr> {
            v.iter().copied().map(OsStr::new).collect()
        }
        assert!(!adb_args_need_server_warm(&to_os(&[])));
        assert!(!adb_args_need_server_warm(&to_os(&["--version"])));
        assert!(!adb_args_need_server_warm(&to_os(&["version"])));
        assert!(!adb_args_need_server_warm(&to_os(&["kill-server"])));
        assert!(!adb_args_need_server_warm(&to_os(&["start-server"])));
        assert!(!adb_args_need_server_warm(&to_os(&["help"])));
        assert!(!adb_args_need_server_warm(&to_os(&["--help"])));
        assert!(!adb_args_need_server_warm(&to_os(&[
            "-P",
            "5038",
            "kill-server"
        ])));
        assert!(!adb_args_need_server_warm(&to_os(&[
            "-H", "10.0.0.2", "devices"
        ])));
        assert!(adb_args_need_server_warm(&to_os(&["devices"])));
        assert!(adb_args_need_server_warm(&to_os(&["devices", "-l"])));
        assert!(adb_args_need_server_warm(&to_os(&[
            "-s", "DEV1", "shell", "id"
        ])));
        assert!(adb_args_need_server_warm(&to_os(&[
            "-H",
            "127.0.0.1",
            "devices"
        ])));

        // Half-initialized/non-ADB socket that closes without `OKAY` must NOT be treated as warm.
        let bad_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_port = bad_listener.local_addr().unwrap().port();
        let bad_srv = thread::spawn(move || {
            if let Ok((sock, _)) = bad_listener.accept() {
                drop(sock);
            }
        });
        assert!(!adb_protocol_ready(bad_port, 150, 200));
        let _ = bad_srv.join();

        // Warm-server fast bypass: when local port answers ADB `000chost:version` with `OKAY`,
        // returns Ok(()) immediately without ever spawning `adb_path` (even with a nonexistent path).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bound_port = listener.local_addr().unwrap().port();
        let mock_srv = thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut req = [0u8; 16];
                if sock.read_exact(&mut req).is_ok() && &req == b"000chost:version" {
                    let _ = sock.write_all(b"OKAY00040029");
                    let _ = sock.flush();
                }
            }
        });
        let nonexistent = PathBuf::from("droiddom_nonexistent_adb_binary_probe");
        let t0 = Instant::now();
        assert!(ensure_adb_server_warm_on_port(&nonexistent, bound_port, 1000).is_ok());
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "warm bypass took {:?}",
            t0.elapsed()
        );
        let _ = mock_srv.join();

        // Cold mock ADB script exiting immediately proceeds cleanly without blocking for TCP port.
        let stage = TempDirGuard::create("droiddom_mock_warm_test").unwrap();
        #[cfg(target_os = "windows")]
        let mock_adb = {
            let p = stage.path().join("mock_adb.cmd");
            fs::write(&p, "@exit /b 0\r\n").unwrap();
            p
        };
        #[cfg(not(target_os = "windows"))]
        let mock_adb = {
            let p = stage.path().join("mock_adb.sh");
            fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        };
        let unused_port = {
            let tmp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            tmp.local_addr().unwrap().port()
        };
        let t1 = Instant::now();
        assert!(ensure_adb_server_warm_on_port(&mock_adb, unused_port, 3000).is_ok());
        assert!(
            t1.elapsed() < Duration::from_millis(2500),
            "mock start-server exit blocked too long: {:?}",
            t1.elapsed()
        );

        #[cfg(target_os = "windows")]
        {
            assert_eq!(proc_tree::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0x0000_2000);
            let (sz, ok) = proc_tree::probe_job_kill_on_close_setup();
            let (si_sz, pi_sz) = detached_win::struct_sizes();
            if cfg!(target_pointer_width = "64") {
                assert_eq!(sz, 144);
                assert_eq!(si_sz, 104);
                assert_eq!(pi_sz, 24);
            } else {
                assert_eq!(sz, 112);
                assert_eq!(si_sz, 68);
                assert_eq!(pi_sz, 16);
            }
            assert!(
                ok,
                "SetInformationJobObject(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) must succeed"
            );

            // Prove CreateProcessW(..., bInheritHandles = FALSE) does NOT inherit parent pipes:
            // closing the parent's inheritable write end must yield immediate EOF on the read end
            // while the spawned sleeping child is still running (`X-P0-07`).
            let ping_exe = env::var_os("SystemRoot")
                .map(|sr| PathBuf::from(sr).join("System32").join("ping.exe"))
                .filter(|p| p.is_file())
                .unwrap_or_else(|| PathBuf::from("ping.exe"));
            let (mut read_pipe, write_pipe) = detached_win::create_inheritable_pipe().unwrap();
            let mut child =
                detached_win::NoInheritChild::spawn(&ping_exe, &["-n", "8", "127.0.0.1"])
                    .expect("NoInheritChild::spawn must succeed");
            drop(write_pipe);
            let t_eof = Instant::now();
            let mut buf = [0u8; 8];
            let n = read_pipe.read(&mut buf).unwrap();
            let still_running = child
                .wait_until(Instant::now() + Duration::from_millis(10))
                .unwrap()
                .is_none();
            child.terminate_and_wait(500);
            assert_eq!(
                n, 0,
                "expected immediate pipe EOF without child inheritance"
            );
            assert!(
                still_running,
                "child should still have been running when pipe reached EOF"
            );
            assert!(
                t_eof.elapsed() < Duration::from_secs(2),
                "pipe read blocked for {:?} — child inherited pipe handle!",
                t_eof.elapsed()
            );
        }
    }

    #[test]
    fn test_x_bug_p1_03_local_archive_private_staging() {
        let src_dir = TempDirGuard::create("droiddom_local_src").unwrap();
        let stage_dir = TempDirGuard::create("droiddom_local_stage").unwrap();
        let src_zip = src_dir.path().join("platform-tools.zip");
        let original = build_minimal_test_zip(&[("platform-tools/adb", b"good-bytes", false)]);
        fs::write(&src_zip, &original).unwrap();

        let staged =
            copy_local_archive_to_private_stage(&src_zip, stage_dir.path(), 1024 * 1024).unwrap();
        assert!(staged.starts_with(stage_dir.path()));

        // Mutating external source after staging must NOT alter the private staged snapshot
        fs::write(&src_zip, b"tampered-after-copy").unwrap();
        assert_eq!(fs::read(&staged).unwrap(), original);

        // `create_new(true)` refuses clobbering an existing staged file
        assert!(
            copy_local_archive_to_private_stage(&src_zip, stage_dir.path(), 1024 * 1024).is_err()
        );

        // Size cap enforced strictly and cleans up partial staged file
        let cap_stage = TempDirGuard::create("droiddom_local_cap").unwrap();
        fs::write(&src_zip, vec![b'A'; 64]).unwrap();
        let cap_err =
            copy_local_archive_to_private_stage(&src_zip, cap_stage.path(), 32).unwrap_err();
        assert!(cap_err.contains("exceeds maximum"), "err={}", cap_err);
        assert!(!cap_stage.path().join("platform-tools.zip").exists());

        // Empty local archive rejected cleanly
        let empty_stage = TempDirGuard::create("droiddom_local_empty").unwrap();
        fs::write(&src_zip, b"").unwrap();
        assert!(copy_local_archive_to_private_stage(&src_zip, empty_stage.path(), 1024).is_err());
        assert!(!empty_stage.path().join("platform-tools.zip").exists());
    }

    #[test]
    fn test_x_p2_20_zip_eocd_comment_spoof_zip64_and_lfh_cd_mismatch() {
        // 1. Spoofed EOCD signature embedded inside a valid ZIP comment must NOT fool validator
        let mut spoofed_comment_zip =
            build_minimal_test_zip(&[("platform-tools/adb", b"payload", false)]);
        let mut fake_eocd = Vec::new();
        fake_eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes()); // fake EOCD sig
        fake_eocd.extend_from_slice(&0u16.to_le_bytes());
        fake_eocd.extend_from_slice(&0u16.to_le_bytes());
        fake_eocd.extend_from_slice(&1u16.to_le_bytes());
        fake_eocd.extend_from_slice(&1u16.to_le_bytes());
        fake_eocd.extend_from_slice(&50u32.to_le_bytes()); // bogus cd_size
        fake_eocd.extend_from_slice(&10u32.to_le_bytes()); // points into LFH, not CD_SIG
        fake_eocd.extend_from_slice(&0u16.to_le_bytes()); // fake comment_len=0 matches EOF!
        let real_eocd_comment_len_off = spoofed_comment_zip.len() - 2;
        spoofed_comment_zip[real_eocd_comment_len_off..real_eocd_comment_len_off + 2]
            .copy_from_slice(&(fake_eocd.len() as u16).to_le_bytes());
        spoofed_comment_zip.extend_from_slice(&fake_eocd);
        assert!(
            validate_zip_archive_entries(&spoofed_comment_zip).is_ok(),
            "valid ZIP with spoofed EOCD inside comment must still validate"
        );

        // 2. ZIP64 sentinels in EOCD (0xFFFF count / 0xFFFFFFFF offset) explicitly rejected
        let mut zip64_eocd = build_minimal_test_zip(&[("platform-tools/adb", b"x", false)]);
        let eocd_off = zip64_eocd.len() - 22;
        zip64_eocd[eocd_off + 10..eocd_off + 12].copy_from_slice(&u16::MAX.to_le_bytes());
        let err_z64_count = validate_zip_archive_entries(&zip64_eocd).unwrap_err();
        assert!(err_z64_count.contains("ZIP64"), "err={}", err_z64_count);

        let mut zip64_offset = build_minimal_test_zip(&[("platform-tools/adb", b"x", false)]);
        let eocd_off2 = zip64_offset.len() - 22;
        zip64_offset[eocd_off2 + 16..eocd_off2 + 20].copy_from_slice(&u32::MAX.to_le_bytes());
        let err_z64_off = validate_zip_archive_entries(&zip64_offset).unwrap_err();
        assert!(err_z64_off.contains("ZIP64"), "err={}", err_z64_off);

        // 3. LFH/CD filename mismatch blocked (zip-slip protection)
        let mut mismatch_zip = build_minimal_test_zip(&[("platform-tools/adb", b"payload", false)]);
        // LFH filename starts at offset 30, length 18 ("platform-tools/adb")
        let evil_lfh_name = b"../evil_zip_slip_x";
        assert_eq!(evil_lfh_name.len(), "platform-tools/adb".len());
        mismatch_zip[30..30 + evil_lfh_name.len()].copy_from_slice(evil_lfh_name);
        let mismatch_err = validate_zip_archive_entries(&mismatch_zip).unwrap_err();
        assert!(
            mismatch_err.contains("LFH/CD mismatch"),
            "err={}",
            mismatch_err
        );
    }

    #[test]
    fn test_x_bug_p1_24_media_scan_parser_and_badges() {
        assert_eq!(
            parse_content_call_scan_result(
                "Result: Bundle[{value=content://media/external/images/media/42}]\n"
            ),
            Some("content://media/external/images/media/42".to_string())
        );
        assert!(
            parse_content_call_scan_result(
                "Result: Bundle[{android.intent.extra.STREAM=Supplier{VAL_PARCELABLE@64+136}}]\n"
            )
            .is_some()
        );
        assert_eq!(
            parse_content_call_scan_result("Result: Bundle[{android.intent.extra.STREAM=null}]\n"),
            None
        );
        assert_eq!(
            parse_content_call_scan_result("Result: Bundle[{value=null}]\n"),
            None
        );
        assert_eq!(
            parse_content_call_scan_result("Error while accessing provider:media\n"),
            None
        );

        assert_eq!(
            format_media_scan_badge(&MediaScanOutcome::Refreshed),
            " [MediaScanner refreshed]"
        );
        assert!(
            !format_media_scan_badge(&MediaScanOutcome::LegacyBroadcastRequested)
                .contains("MediaScanner refreshed")
        );
        assert_eq!(
            format_media_scan_badge(&MediaScanOutcome::Failed),
            " [MediaScanner scan failed]"
        );
        assert_eq!(format_media_scan_badge(&MediaScanOutcome::Skipped), "");
    }
}
