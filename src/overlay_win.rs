use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{UserAttentionType, Window, WindowBuilder};
use wry::{WebContext, WebView, WebViewBuilder};

#[derive(Debug, Clone)]
pub enum OverlayCmd {
    Drag,
    Minimize,
    TogglePin,
    SetPinned(bool),
    /// Applies OS always-on-top + JS sync without re-persisting prefs (`X-P2-07`).
    ApplyPinned(bool),
    SetExpanded(bool),
    SetViewport {
        phys_w: u32,
        phys_h: u32,
        rotation: i32,
    },
    SetZoom(f64),
    /// Toggles between normal zoom (1.0) and monitor-clamped fit-expand zoom (~1.35) (`Alt+F`).
    ToggleFitExpand,
    /// Resets window zoom cleanly back to 1.0 (`Alt+W`).
    ResetZoom,
    SyncState,
    /// Un-minimizes, raises/focuses, and flashes taskbar attention for human handoff (`R2-P1-12`).
    Attention,
    /// User-initiated close (restores `user` gate -> `agent` and sets dismissed flag).
    Close,
    /// Server/parent-initiated shutdown (restores `user` gate -> `agent` without marking user dismissed).
    Shutdown,
    /// Internal signal from the background close-drain thread once `on_close` has completed (`X-BUG-P1-07`).
    #[doc(hidden)]
    ExitReady,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomTelemetry {
    pub requested_zoom: f64,
    pub effective_zoom: f64,
    pub fit_expanded: bool,
    pub clamped_by_monitor: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct OverlayGeometryResult {
    pub rect: LogicalRect,
    pub effective_zoom: f64,
    pub clamped_by_monitor: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct LogicalRect {
    pub pos: LogicalPosition<f64>,
    pub size: LogicalSize<f64>,
}

impl LogicalRect {
    pub fn new(pos: LogicalPosition<f64>, size: LogicalSize<f64>) -> Self {
        Self { pos, size }
    }
}

pub const COMPACT_WIDTH: f64 = 456.0;
#[allow(dead_code)]
pub const EXPANDED_WIDTH: f64 = 736.0;
pub const OVERLAY_HEIGHT: f64 = 898.0;

const BASE_CHROME_W: f64 = 104.0;
const DRAWER_CHROME_W: f64 = 276.0;
const BASE_CHROME_H: f64 = 158.0;
const DEFAULT_MON_W: f64 = 1920.0;
const DEFAULT_MON_H: f64 = 1080.0;
/// Preferred minimum window footprint; never enforced beyond the real work area so tiny
/// screens (e.g. 400x300 logical) still get a window that fits entirely on-screen.
const MIN_WIN_W: f64 = 320.0;
const MIN_WIN_H: f64 = 280.0;
const FIT_EXPAND_ZOOM: f64 = 1.35;

#[derive(Debug, Clone, Copy)]
struct OverlayLayoutState {
    phys_w: u32,
    phys_h: u32,
    rotation: i32,
    expanded: bool,
    zoom: f64,
    fit_expanded: bool,
    pre_fit_zoom: f64,
    pinned: bool,
    /// Preserved compact horizontal anchor when drawer expansion clamps leftward (`X-P2-02`).
    preferred_anchor_x: Option<f64>,
    /// Horizontal position applied after expanding, used to detect manual drag while open.
    expanded_applied_x: Option<f64>,
    last_zoom: ZoomTelemetry,
}

impl OverlayLayoutState {
    fn zoom_telemetry(&self) -> ZoomTelemetry {
        self.last_zoom
    }

    fn update_zoom_telemetry(&mut self, geo: OverlayGeometryResult) {
        self.last_zoom = ZoomTelemetry {
            requested_zoom: self.zoom,
            effective_zoom: geo.effective_zoom,
            fit_expanded: self.fit_expanded,
            clamped_by_monitor: geo.clamped_by_monitor,
        };
    }

    fn clear_drawer_anchor(&mut self) {
        self.preferred_anchor_x = None;
        self.expanded_applied_x = None;
    }
}

/// Adjusts `old_rect` before drawer expand/collapse so a right-docked compact window returns to
/// its `preferred_anchor_x` after closing the drawer unless the user dragged it while open (`X-P2-02`).
fn resolve_drawer_anchor_rect(
    old_rect: Option<LogicalRect>,
    preferred_anchor_x: &mut Option<f64>,
    expanded_applied_x: &mut Option<f64>,
    was_expanded: bool,
    now_expanded: bool,
) -> Option<LogicalRect> {
    if !was_expanded && now_expanded {
        if let Some(r) = old_rect {
            *preferred_anchor_x = Some(r.pos.x);
        }
        *expanded_applied_x = None;
        old_rect
    } else if was_expanded && !now_expanded {
        let anchor = preferred_anchor_x.take();
        let applied = expanded_applied_x.take();
        old_rect.map(|mut r| {
            if let Some(ax) = anchor {
                let user_dragged = applied.is_some_and(|ex| (r.pos.x - ex).abs() > 4.0);
                if !user_dragged {
                    r.pos.x = ax;
                }
            }
            r
        })
    } else {
        old_rect
    }
}

fn apply_toggle_fit_expand(state: &mut OverlayLayoutState) -> bool {
    let prev_zoom = state.zoom;
    if !state.fit_expanded && state.zoom < FIT_EXPAND_ZOOM - 0.05 {
        state.pre_fit_zoom = state.zoom.clamp(0.5, 1.5);
        state.zoom = FIT_EXPAND_ZOOM;
        state.fit_expanded = true;
    } else {
        let target = if state.fit_expanded && (state.pre_fit_zoom - FIT_EXPAND_ZOOM).abs() > 0.05 {
            state.pre_fit_zoom.clamp(0.5, 1.5)
        } else {
            1.0
        };
        state.zoom = target;
        state.fit_expanded = false;
    }
    (state.zoom - prev_zoom).abs() > 0.005
}

fn apply_reset_zoom(state: &mut OverlayLayoutState) -> bool {
    let prev_zoom = state.zoom;
    state.zoom = 1.0;
    state.fit_expanded = false;
    state.pre_fit_zoom = 1.0;
    (state.zoom - prev_zoom).abs() > 0.005
}

/// Computes aspect-preserving, monitor-clamped native overlay position, logical size, and
/// effective zoom telemetry (`X-P2-03`, `X-P2-04`).
///
/// When `already_excludes_taskbar` is `true` (e.g. Win32 `GetMonitorInfoW().rcWork`), the extra
/// 4% bottom taskbar deduction is NOT doubled (`X-P2-03`).
pub fn compute_overlay_geometry_detailed(
    viewport: (u32, u32),
    expanded: bool,
    zoom: f64,
    monitor: LogicalRect,
    already_excludes_taskbar: bool,
    old_rect: Option<LogicalRect>,
    is_orientation_change: bool,
) -> OverlayGeometryResult {
    let pw = viewport.0.max(1) as f64;
    let ph = viewport.1.max(1) as f64;
    let zoom_clamped = if zoom.is_finite() {
        zoom.clamp(0.5, 1.5)
    } else {
        1.0
    };

    let mon_pos = if monitor.pos.x.is_finite() && monitor.pos.y.is_finite() {
        monitor.pos
    } else {
        LogicalPosition::new(0.0, 0.0)
    };
    // Only fall back to defaults for genuinely invalid areas; small-but-real screens keep
    // their true size so the window is shrunk to fit instead of overflowing.
    let mon_w = if monitor.size.width.is_finite() && monitor.size.width >= 1.0 {
        monitor.size.width
    } else {
        DEFAULT_MON_W
    };
    let mon_h = if monitor.size.height.is_finite() && monitor.size.height >= 1.0 {
        monitor.size.height
    } else {
        DEFAULT_MON_H
    };

    // Subtle breathing margin around the transparent window, never exceeding the area itself.
    // When `monitor` already excludes the OS taskbar (Win32 `rcWork`), avoid double-deducting.
    let avail_w = (mon_w * 0.92).max(MIN_WIN_W.min(mon_w));
    let avail_h_factor = if already_excludes_taskbar { 0.96 } else { 0.90 };
    let avail_h = (mon_h * avail_h_factor).max(MIN_WIN_H.min(mon_h));
    let max_win_w = avail_w.floor().max(1.0);
    let max_win_h = avail_h.floor().max(1.0);

    let chrome_w = BASE_CHROME_W + if expanded { DRAWER_CHROME_W } else { 0.0 };
    let chrome_h = BASE_CHROME_H;

    let is_landscape = pw > ph;
    let base_max_w_1x = if is_landscape { 740.0 } else { 380.0 };
    let base_max_h_1x = if is_landscape { 460.0 } else { 720.0 };
    let base_max_w = base_max_w_1x * zoom_clamped;
    let base_max_h = base_max_h_1x * zoom_clamped;

    let max_screen_w = (avail_w - chrome_w).max(180.0).min(base_max_w);
    let max_screen_h = (avail_h - chrome_h).max(160.0).min(base_max_h);

    let aspect = pw / ph;
    let mut screen_h = max_screen_h;
    let mut screen_w = screen_h * aspect;
    if screen_w > max_screen_w {
        screen_w = max_screen_w;
        screen_h = screen_w / aspect;
    }

    // Reference 1.0x un-clamped screen height for honest effectiveZoom / clampedByMonitor telemetry
    let mut ref_h = base_max_h_1x;
    let ref_w = ref_h * aspect;
    if ref_w > base_max_w_1x {
        ref_h = base_max_w_1x / aspect;
    }

    let min_content_w = if is_landscape { 340.0 } else { 270.0 };
    let win_w = (screen_w.max(min_content_w) + chrome_w)
        .ceil()
        .min(max_win_w);
    let win_h = (screen_h + chrome_h).ceil().min(max_win_h);

    let actual_h = screen_h
        .min((win_h - chrome_h).max(1.0))
        .min(((win_w - chrome_w).max(1.0)) / aspect);
    let effective_zoom = (actual_h / ref_h.max(1.0)).clamp(0.25, 1.5);
    let clamped_by_monitor = (zoom_clamped - effective_zoom) > 0.02;

    let (raw_x, raw_y) = match old_rect {
        Some(prev) if is_orientation_change => (
            prev.pos.x + (prev.size.width - win_w) * 0.5,
            prev.pos.y + (prev.size.height - win_h) * 0.5,
        ),
        Some(prev) => (prev.pos.x, prev.pos.y),
        None => {
            // Place cleanly toward right-center so an IDE on the left stays unobstructed
            let x = mon_pos.x + ((mon_w - win_w) * 0.84).max(12.0);
            let usable_h = if already_excludes_taskbar {
                mon_h
            } else {
                mon_h * 0.94
            };
            let y = mon_pos.y + ((usable_h - win_h) * 0.5).max(12.0);
            (x, y)
        }
    };

    let min_x = mon_pos.x;
    let max_x = (mon_pos.x + mon_w - win_w).max(min_x);
    let min_y = mon_pos.y;
    // Keep bottom above taskbar ONLY when `monitor` is full bounds rather than OS work area (`X-P2-03`)
    let bottom_factor = if already_excludes_taskbar { 1.0 } else { 0.96 };
    let max_y = (mon_pos.y + mon_h * bottom_factor - win_h).max(min_y);

    OverlayGeometryResult {
        rect: LogicalRect::new(
            LogicalPosition::new(
                snap_within(raw_x, min_x, max_x),
                snap_within(raw_y, min_y, max_y),
            ),
            LogicalSize::new(win_w, win_h),
        ),
        effective_zoom,
        clamped_by_monitor,
    }
}

#[allow(dead_code)]
pub fn compute_overlay_geometry(
    viewport: (u32, u32),
    expanded: bool,
    zoom: f64,
    monitor: LogicalRect,
    old_rect: Option<LogicalRect>,
    is_orientation_change: bool,
) -> LogicalRect {
    compute_overlay_geometry_detailed(
        viewport,
        expanded,
        zoom,
        monitor,
        false,
        old_rect,
        is_orientation_change,
    )
    .rect
}

/// Rounds `v` to a whole logical pixel while staying inside `[lo, hi]` (rounding never pushes
/// the window past the area edge; non-finite input snaps to `lo`).
fn snap_within(v: f64, lo: f64, hi: f64) -> f64 {
    let v = if v.is_finite() { v } else { lo };
    let lo_i = lo.ceil();
    let hi_i = hi.floor().max(lo_i);
    v.round().clamp(lo_i, hi_i)
}

/// Final safety clamp: shrinks `rect` to fit `area` and moves it fully inside it.
fn clamp_rect_to_area(rect: LogicalRect, area: LogicalRect) -> LogicalRect {
    let area_w = area.size.width.max(1.0);
    let area_h = area.size.height.max(1.0);
    let w = if rect.size.width.is_finite() {
        rect.size.width.clamp(1.0, area_w.floor().max(1.0))
    } else {
        area_w.floor().max(1.0)
    };
    let h = if rect.size.height.is_finite() {
        rect.size.height.clamp(1.0, area_h.floor().max(1.0))
    } else {
        area_h.floor().max(1.0)
    };
    let x = snap_within(rect.pos.x, area.pos.x, area.pos.x + area_w - w);
    let y = snap_within(rect.pos.y, area.pos.y, area.pos.y + area_h - h);
    LogicalRect::new(LogicalPosition::new(x, y), LogicalSize::new(w, h))
}

/// Geometry applied when the window lands on a monitor with a different DPI: recomputes the
/// layout against the *new* monitor's work area and clamps BOTH size and position inside it
/// (`P1-36`: previously only the size was adjusted, leaving the window partly off-screen).
fn dpi_change_geometry_detailed(
    state: &OverlayLayoutState,
    work_area: LogicalRect,
    already_excludes_taskbar: bool,
    old_rect: Option<LogicalRect>,
) -> OverlayGeometryResult {
    let mut res = compute_overlay_geometry_detailed(
        (state.phys_w, state.phys_h),
        state.expanded,
        state.zoom,
        work_area,
        already_excludes_taskbar,
        old_rect,
        false,
    );
    res.rect = clamp_rect_to_area(res.rect, work_area);
    res
}

#[cfg(test)]
fn dpi_change_geometry(
    state: &OverlayLayoutState,
    work_area: LogicalRect,
    old_rect: Option<LogicalRect>,
) -> LogicalRect {
    dpi_change_geometry_detailed(state, work_area, false, old_rect).rect
}

fn sanitize_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale.max(0.5)
    } else {
        1.0
    }
}

/// Converts a physical Win32-style `(left, top, right, bottom)` work-area rect to logical units.
#[cfg(any(target_os = "windows", test))]
fn physical_work_area_to_logical(rect: (i32, i32, i32, i32), scale: f64) -> Option<LogicalRect> {
    let (left, top, right, bottom) = rect;
    if right <= left || bottom <= top {
        return None;
    }
    let s = sanitize_scale(scale);
    Some(LogicalRect::new(
        LogicalPosition::new(left as f64 / s, top as f64 / s),
        LogicalSize::new(
            (right as f64 - left as f64) / s,
            (bottom as f64 - top as f64) / s,
        ),
    ))
}

/// Minimal Win32 FFI (no extra crates): monitor work area + process liveness.
#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    const MONITOR_DEFAULTTONEAREST: u32 = 0x0000_0002;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MonitorFromWindow(hwnd: *mut c_void, flags: u32) -> *mut c_void;
        fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    /// Physical `(left, top, right, bottom)` of the work area (taskbar excluded) of the monitor
    /// nearest to `hwnd`.
    pub(super) fn monitor_work_area(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
        if hwnd == 0 {
            return None;
        }
        let mut info = MonitorInfo {
            cb_size: std::mem::size_of::<MonitorInfo>() as u32,
            ..Default::default()
        };
        // SAFETY: `hwnd` is a live window handle owned by tao on this thread; `info` is a
        // properly sized, initialized MONITORINFO that outlives the call.
        let ok = unsafe {
            let monitor = MonitorFromWindow(hwnd as *mut c_void, MONITOR_DEFAULTTONEAREST);
            !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0
        };
        if !ok {
            return None;
        }
        let _ = (info.rc_monitor, info.dw_flags);
        let w = info.rc_work;
        Some((w.left, w.top, w.right, w.bottom))
    }

    pub(super) fn is_pid_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        // SAFETY: plain Win32 calls with valid arguments; the handle is closed before return.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // Access denied => the process exists under higher privilege.
                return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            let _ = CloseHandle(h);
            ok && code == STILL_ACTIVE
        }
    }
}

#[cfg(target_os = "windows")]
fn is_pid_alive(pid: u32) -> bool {
    win32::is_pid_alive(pid)
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signal 0 performs only an existence/permission check.
    let r = unsafe { kill(pid as i32, 0) };
    // EPERM (1) means the process exists but belongs to another user.
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
}

#[cfg(not(any(target_os = "windows", unix)))]
fn is_pid_alive(_pid: u32) -> bool {
    // Unknown platform: be conservative and never prune.
    true
}

#[cfg(target_os = "windows")]
const GPU_WEBVIEW_BROWSER_ARGS: &str = concat!(
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection ",
    "--enable-gpu-rasterization --enable-zero-copy ",
    "--disable-background-networking --disable-component-update ",
    "--disable-sync --disable-extensions --disable-speech-api"
);

fn webview_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let dir = env::var_os("LOCALAPPDATA")
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(p).join("droiddom").join("webview2"))
        .unwrap_or_else(|| crate::adb::private_state_dir().join("webview2"));
    #[cfg(not(target_os = "windows"))]
    let dir = crate::adb::private_state_dir().join("webview");
    dir
}

fn ensure_private_webview_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| {
        format!(
            "failed creating WebView data directory '{}': {}",
            dir.display(),
            e
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
const WEBVIEW_ENGINE: &str = "WebView2";
#[cfg(target_os = "linux")]
const WEBVIEW_ENGINE: &str = "WebKitGTK";
#[cfg(target_os = "macos")]
const WEBVIEW_ENGINE: &str = "WKWebView";
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
const WEBVIEW_ENGINE: &str = "WebView";

/// Actionable GUI prerequisite hint appended to every native-init error (`P1-07`), so the
/// browser-fallback log tells the user exactly what to install to get the native overlay.
fn native_overlay_prerequisite_hint() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "Native overlay prerequisite: the Microsoft Edge WebView2 Runtime (Evergreen) must be installed - get it from https://developer.microsoft.com/microsoft-edge/webview2/ or run `winget install Microsoft.EdgeWebView2Runtime`."
    }
    #[cfg(target_os = "linux")]
    {
        "Native overlay prerequisites: GTK 3 + webkit2gtk-4.1 (e.g. `sudo apt install libwebkit2gtk-4.1-0 libgtk-3-0`, `sudo dnf install webkit2gtk4.1`) and a running X11 or Wayland desktop session (DISPLAY or WAYLAND_DISPLAY set)."
    }
    #[cfg(target_os = "macos")]
    {
        "Native overlay prerequisites: macOS 10.15+ (system WKWebView) and an active GUI login session."
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        "Native overlay prerequisites: a desktop GUI session with a supported system WebView."
    }
}

fn with_prerequisite_hint(err: impl std::fmt::Display) -> String {
    format!("{}. {}", err, native_overlay_prerequisite_hint())
}

/// Cheap pre-flight so a headless Linux host returns a clean `Err` instead of tao panicking in
/// `gtk::init()`.
fn gui_session_precheck() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let set = |k: &str| env::var_os(k).is_some_and(|v| !v.is_empty());
        if !set("DISPLAY") && !set("WAYLAND_DISPLAY") {
            return Err(
                "no graphical session detected (neither DISPLAY nor WAYLAND_DISPLAY is set)"
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WebViewInitAttempt {
    label: &'static str,
    data_dir: PathBuf,
    use_gpu_args: bool,
    cleanup_on_exit: bool,
}

fn webview_init_attempts(pid: u32) -> [WebViewInitAttempt; 3] {
    let temp = env::temp_dir();
    [
        WebViewInitAttempt {
            label: "primary shared profile (GPU args)",
            data_dir: webview_data_dir(),
            use_gpu_args: true,
            cleanup_on_exit: false,
        },
        WebViewInitAttempt {
            label: "isolated unique temp profile (GPU args)",
            data_dir: temp.join(unique_wv2_dir_name(pid)),
            use_gpu_args: true,
            cleanup_on_exit: true,
        },
        WebViewInitAttempt {
            label: "isolated unique temp safe profile (default args)",
            data_dir: temp.join(unique_wv2_dir_name(pid)),
            use_gpu_args: false,
            cleanup_on_exit: true,
        },
    ]
}

/// Prefix of per-attempt isolated WebView profile directories in the OS temp dir (`P2-02`).
const WV2_TEMP_PREFIX: &str = "droiddom-wv2-";
/// Prefix used by older builds (`droiddom-webview2-<pid>[-safe]`); pruned as orphans too.
/// Note the shared non-Windows profile `droiddom-webview2` (no trailing dash) never matches.
const LEGACY_WV2_TEMP_PREFIX: &str = "droiddom-webview2-";
const WV2_ORPHAN_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const CLEANUP_RETRIES: u32 = 8;

/// Process-unique, unpredictable 64-bit hex suffix without extra crates: std `RandomState`
/// keys are randomly seeded per process (and advanced per instance), mixed with wall-clock
/// nanos, PID and a monotonic counter.
fn random_hex_suffix() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u128(nanos);
    h.write_u32(std::process::id());
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    format!("{:016x}", h.finish())
}

/// `droiddom-wv2-<pid>-<randhex>`: unique per attempt so a stale/locked directory from a
/// crashed run with a recycled PID can never collide with a fresh profile.
fn unique_wv2_dir_name(pid: u32) -> String {
    format!("{}{}-{}", WV2_TEMP_PREFIX, pid, random_hex_suffix())
}

/// Extracts the owning PID from a (current or legacy) isolated profile directory name.
fn parse_wv2_dir_pid(name: &str) -> Option<u32> {
    let rest = name
        .strip_prefix(WV2_TEMP_PREFIX)
        .or_else(|| name.strip_prefix(LEGACY_WV2_TEMP_PREFIX))?;
    let pid_part = rest.split('-').next()?;
    if pid_part.is_empty() || !pid_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pid_part.parse().ok()
}

/// A temp profile dir is an orphan only if it is ours by name, not owned by this process,
/// has been idle for at least 24h (unknown age => keep) and its owning PID is gone.
fn is_orphan_wv2_dir(
    name: &str,
    idle_age: Option<Duration>,
    current_pid: u32,
    pid_alive: &dyn Fn(u32) -> bool,
) -> bool {
    let Some(pid) = parse_wv2_dir_pid(name) else {
        return false;
    };
    if pid == current_pid {
        return false;
    }
    match idle_age {
        Some(age) if age >= WV2_ORPHAN_MAX_AGE => !pid_alive(pid),
        _ => false,
    }
}

/// Idle age of a directory tree = time since its most recently modified entry (bounded walk,
/// so a live WebView2 profile that keeps writing deep inside is never seen as idle).
fn dir_idle_age(dir: &Path) -> Option<Duration> {
    fn walk(path: &Path, depth: u32, budget: &mut u32, newest: &mut Option<SystemTime>) {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if let Ok(m) = meta.modified() {
            *newest = Some(newest.map_or(m, |n| n.max(m)));
        }
        if depth == 0 || !meta.is_dir() {
            return;
        }
        let Ok(rd) = std::fs::read_dir(path) else {
            return;
        };
        for entry in rd.flatten() {
            if *budget == 0 {
                return;
            }
            *budget -= 1;
            walk(&entry.path(), depth - 1, budget, newest);
        }
    }
    let mut newest = None;
    let mut budget = 4096u32;
    walk(dir, 4, &mut budget, &mut newest);
    let newest = newest?;
    Some(
        SystemTime::now()
            .duration_since(newest)
            .unwrap_or(Duration::ZERO),
    )
}

/// Removes orphaned isolated profile dirs under `root`; returns the removed paths. Errors are
/// ignored (a locked dir simply stays until a later start).
fn prune_orphan_wv2_dirs_with(
    root: &Path,
    current_pid: u32,
    idle_age_of: &dyn Fn(&Path) -> Option<Duration>,
    pid_alive: &dyn Fn(u32) -> bool,
) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return removed;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if parse_wv2_dir_pid(name).is_none() {
            continue;
        }
        let path = entry.path();
        if is_orphan_wv2_dir(name, idle_age_of(&path), current_pid, pid_alive)
            && std::fs::remove_dir_all(&path).is_ok()
        {
            removed.push(path);
        }
    }
    removed
}

/// Best-effort background prune of orphaned `droiddom-wv2-*` temp profiles older than 24h.
fn spawn_orphan_wv2_prune() {
    let _ = thread::Builder::new()
        .name("droiddom-wv2-prune".into())
        .spawn(|| {
            let removed = prune_orphan_wv2_dirs_with(
                &env::temp_dir(),
                std::process::id(),
                &dir_idle_age,
                &is_pid_alive,
            );
            if !removed.is_empty() {
                eprintln!(
                    "[DroidDOM] Pruned {} orphaned temporary WebView profile dir(s).",
                    removed.len()
                );
            }
        });
}

/// Removes an isolated temp profile with backoff retries (WebView2 browser processes may hold
/// file locks briefly after the controller is dropped). Returns `false` if the dir remains; it
/// is then picked up by the orphan prune on a later start.
fn cleanup_temp_webview_dir(dir: &Path) -> bool {
    if !dir.exists() {
        return true;
    }
    let mut last_err = None;
    for attempt in 0..CLEANUP_RETRIES {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < CLEANUP_RETRIES {
                    thread::sleep(Duration::from_millis(25 * u64::from(attempt + 1)));
                }
            }
        }
    }
    if !dir.exists() {
        return true;
    }
    eprintln!(
        "[DroidDOM] Warning: could not remove temporary WebView profile '{}' after {} attempts ({}); it will be pruned on a later start.",
        dir.display(),
        CLEANUP_RETRIES,
        last_err.map(|e| e.to_string()).unwrap_or_default()
    );
    false
}

fn run_webview_init_attempts<T, F>(
    attempts: &[WebViewInitAttempt],
    mut build_fn: F,
) -> Result<(T, Option<PathBuf>), String>
where
    F: FnMut(&WebViewInitAttempt) -> Result<T, String>,
{
    let total = attempts.len();
    let mut errors = Vec::with_capacity(total);
    for (idx, attempt) in attempts.iter().enumerate() {
        let step = idx + 1;
        match build_fn(attempt) {
            Ok(val) => {
                if idx > 0 {
                    eprintln!(
                        "[DroidDOM] Native {} overlay recovered on attempt {}/{} ({}, dir='{}').",
                        WEBVIEW_ENGINE,
                        step,
                        total,
                        attempt.label,
                        attempt.data_dir.display()
                    );
                }
                let cleanup_dir = attempt.cleanup_on_exit.then(|| attempt.data_dir.clone());
                return Ok((val, cleanup_dir));
            }
            Err(err) => {
                if attempt.cleanup_on_exit {
                    cleanup_temp_webview_dir(&attempt.data_dir);
                }
                if step < total {
                    eprintln!(
                        "[DroidDOM] Native {} attempt {}/{} ({}, dir='{}') failed ({}); retrying with {}...",
                        WEBVIEW_ENGINE,
                        step,
                        total,
                        attempt.label,
                        attempt.data_dir.display(),
                        err,
                        attempts[idx + 1].label
                    );
                } else {
                    eprintln!(
                        "[DroidDOM] Native {} attempt {}/{} ({}, dir='{}') failed ({}).",
                        WEBVIEW_ENGINE,
                        step,
                        total,
                        attempt.label,
                        attempt.data_dir.display(),
                        err
                    );
                }
                errors.push(format!(
                    "attempt {}/{} [{}]: {}",
                    step, total, attempt.label, err
                ));
            }
        }
    }
    Err(format!(
        "Failed initializing transparent {} overlay after {} attempts ({})",
        WEBVIEW_ENGINE,
        total,
        errors.join("; ")
    ))
}

fn build_webview_for_attempt(
    window: &Window,
    url: &str,
    proxy: &EventLoopProxy<OverlayCmd>,
    attempt: &WebViewInitAttempt,
) -> Result<(WebContext, WebView), String> {
    // Isolated attempt dirs are uniquely named per attempt (`P2-02`), so there is nothing stale
    // to pre-delete here; a failed build drops the partially created WebView/WebContext when
    // this function returns, BEFORE the caller removes the directory.
    ensure_private_webview_dir(&attempt.data_dir)?;

    let mut web_context = WebContext::new(Some(attempt.data_dir.clone()));
    let ipc_proxy = proxy.clone();
    #[allow(unused_mut)]
    let mut builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_devtools(false)
        .with_clipboard(true)
        .with_hotkeys_zoom(false)
        .with_url(url)
        .with_ipc_handler(move |req| {
            if let Some(cmd) = parse_ipc_command(req.body()) {
                let _ = ipc_proxy.send_event(cmd);
            }
        });

    #[cfg(target_os = "windows")]
    {
        use wry::WebViewBuilderExtWindows;
        if attempt.use_gpu_args {
            builder = builder.with_additional_browser_args(GPU_WEBVIEW_BROWSER_ARGS);
        }
        builder = builder
            .with_default_context_menus(false)
            .with_browser_accelerator_keys(false);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = attempt.use_gpu_args;
    }

    // P1-32: on Linux, attach to tao's GTK container. The raw-window-handle path requires an
    // Xlib handle and always fails under native Wayland (tao hands out a Wayland handle).
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window
            .default_vbox()
            .ok_or_else(|| "tao window has no default GTK vbox container".to_string())?;
        builder.build_gtk(vbox).map_err(|e| format!("{}", e))?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(window).map_err(|e| format!("{}", e))?;
    Ok((web_context, webview))
}

struct OwnedWebView {
    webview: Option<WebView>,
    web_context: Option<WebContext>,
    temp_data_dir: Option<PathBuf>,
}

impl OwnedWebView {
    fn new(web_context: WebContext, webview: WebView, temp_data_dir: Option<PathBuf>) -> Self {
        Self {
            webview: Some(webview),
            web_context: Some(web_context),
            temp_data_dir,
        }
    }

    fn as_ref(&self) -> Option<&WebView> {
        self.webview.as_ref()
    }

    fn close_and_cleanup(&mut self) {
        // Drop WebView (then its WebContext) first so WebView2 closes its COM controller and
        // releases directory locks before removing any isolated temporary profile directory.
        drop(self.webview.take());
        drop(self.web_context.take());
        if let Some(dir) = self.temp_data_dir.take() {
            let _ = cleanup_temp_webview_dir(&dir);
        }
    }
}

impl Drop for OwnedWebView {
    fn drop(&mut self) {
        self.close_and_cleanup();
    }
}

fn current_monitor_logical_rect(window: &Window) -> LogicalRect {
    if let Some(mon) = window
        .current_monitor()
        .or_else(|| window.primary_monitor())
    {
        let scale = sanitize_scale(mon.scale_factor());
        let pos = mon.position().to_logical::<f64>(scale);
        let size = mon.size().to_logical::<f64>(scale);
        return LogicalRect::new(pos, size);
    }
    LogicalRect::new(
        LogicalPosition::new(0.0, 0.0),
        LogicalSize::new(DEFAULT_MON_W, DEFAULT_MON_H),
    )
}

fn is_wayland_session() -> bool {
    #[cfg(target_os = "linux")]
    {
        env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            || env::var("XDG_SESSION_TYPE")
                .map(|v| v.eq_ignore_ascii_case("wayland"))
                .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Usable work area of the monitor hosting `window`, plus `already_excludes_taskbar` (`X-P2-03`).
/// Windows queries `MonitorFromWindow` + `GetMonitorInfoW().rcWork` (`already_excludes_taskbar = true`);
/// other platforms fall back to tao's full monitor bounds (`already_excludes_taskbar = false`).
fn current_work_area_logical(window: &Window, scale: f64) -> (LogicalRect, bool) {
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        if let Some(rect) = win32::monitor_work_area(window.hwnd())
            .and_then(|r| physical_work_area_to_logical(r, scale))
        {
            return (rect, true);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = scale;
    }
    (current_monitor_logical_rect(window), false)
}

fn window_logical_rect_from_physical_size(
    window: &Window,
    phys_size: PhysicalSize<u32>,
    scale: f64,
) -> Option<LogicalRect> {
    let scale = sanitize_scale(scale);
    let pos = window.outer_position().ok()?.to_logical::<f64>(scale);
    let size = phys_size.to_logical::<f64>(scale);
    if size.width < 10.0 || size.height < 10.0 {
        return None;
    }
    Some(LogicalRect::new(pos, size))
}

fn current_window_logical_rect(window: &Window, scale: f64) -> Option<LogicalRect> {
    window_logical_rect_from_physical_size(window, window.inner_size(), scale)
}

fn apply_layout(
    window: &Window,
    state: &mut OverlayLayoutState,
    is_orientation_change: bool,
    was_expanded: bool,
) {
    let scale = window.scale_factor();
    let (work_area, already_excludes_taskbar) = current_work_area_logical(window, scale);
    let raw_old_rect = current_window_logical_rect(window, scale);
    let old_rect = if is_orientation_change {
        state.clear_drawer_anchor();
        raw_old_rect
    } else {
        resolve_drawer_anchor_rect(
            raw_old_rect,
            &mut state.preferred_anchor_x,
            &mut state.expanded_applied_x,
            was_expanded,
            state.expanded,
        )
    };
    let res = compute_overlay_geometry_detailed(
        (state.phys_w, state.phys_h),
        state.expanded,
        state.zoom,
        work_area,
        already_excludes_taskbar,
        old_rect,
        is_orientation_change,
    );
    if !was_expanded && state.expanded {
        state.expanded_applied_x = Some(res.rect.pos.x);
    }
    state.update_zoom_telemetry(res);
    window.set_inner_size(res.rect.size);
    if !is_wayland_session() {
        window.set_outer_position(res.rect.pos);
    }
}

/// Deferred half of the DPI-change fix: tao repositions the window itself right after the
/// `ScaleFactorChanged` callback, so the position clamp is re-applied once the event batch has
/// drained. Only touches the window when it actually lies (partly) outside the work area or
/// has the wrong size, to avoid fighting an in-progress drag.
fn apply_dpi_clamp(window: &Window, state: &mut OverlayLayoutState) {
    let scale = window.scale_factor();
    let (work_area, already_excludes_taskbar) = current_work_area_logical(window, scale);
    let Some(old_rect) = current_window_logical_rect(window, scale) else {
        return;
    };
    let res =
        dpi_change_geometry_detailed(state, work_area, already_excludes_taskbar, Some(old_rect));
    state.update_zoom_telemetry(res);
    let next = res.rect;
    let moved =
        (next.pos.x - old_rect.pos.x).abs() > 1.0 || (next.pos.y - old_rect.pos.y).abs() > 1.0;
    let resized = (next.size.width - old_rect.size.width).abs() > 1.0
        || (next.size.height - old_rect.size.height).abs() > 1.0;
    if resized {
        window.set_inner_size(next.size);
    }
    if (moved || resized) && !is_wayland_session() {
        window.set_outer_position(next.pos);
    }
}

fn set_webview_suspended(webview: &WebView, suspended_flag: &mut bool, want_suspended: bool) {
    if *suspended_flag == want_suspended {
        return;
    }
    *suspended_flag = want_suspended;
    let js = if want_suspended {
        "window.__setOverlaySuspended?.(true)"
    } else {
        "window.__setOverlaySuspended?.(false)"
    };
    let _ = webview.evaluate_script(js);

    #[cfg(target_os = "windows")]
    {
        use wry::{MemoryUsageLevel, WebViewExtWindows};
        let level = if want_suspended {
            MemoryUsageLevel::Low
        } else {
            MemoryUsageLevel::Normal
        };
        let _ = webview.set_memory_usage_level(level);
    }
}

pub type OnPinChange = Box<dyn Fn(bool) + Send>;
pub type OnZoomChange = Box<dyn Fn(ZoomTelemetry) + Send>;
pub type OnOverlayClose = Box<dyn FnOnce(bool) + Send>;

#[derive(Default)]
pub struct OverlayCallbacks {
    pub on_pin_change: Option<OnPinChange>,
    pub on_zoom_change: Option<OnZoomChange>,
    pub on_close: Option<OnOverlayClose>,
}

fn sync_js_overlay_state(
    webview: &WebView,
    state: &OverlayLayoutState,
    on_zoom_change: Option<&(dyn Fn(ZoomTelemetry) + Send + 'static)>,
) {
    let z = state.zoom_telemetry();
    let script = format!(
        "(function(){{\
         var zs={{requestedZoom:{:.3},effectiveZoom:{:.3},fitExpanded:{},clampedByMonitor:{}}};\
         window.__setPinnedState?.({});\
         if(typeof window.__droiddomZoomState===\"function\"){{window.__droiddomZoomState(zs);}}\
         else{{window.__droiddomZoomState=zs;}}\
         window.__setZoomState?.(zs.effectiveZoom,zs);\
         try{{window.dispatchEvent(new CustomEvent(\"droiddom:zoom_update\",{{detail:zs}}));}}catch(_e){{}}\
         }})();",
        z.requested_zoom, z.effective_zoom, z.fit_expanded, z.clamped_by_monitor, state.pinned
    );
    let _ = webview.evaluate_script(&script);
    if let Some(cb) = on_zoom_change {
        cb(z);
    }
}

fn parse_ipc_command(body: &str) -> Option<OverlayCmd> {
    let trimmed = body.trim();
    match trimmed {
        "drag" => Some(OverlayCmd::Drag),
        "minimize" => Some(OverlayCmd::Minimize),
        "toggle_pin" => Some(OverlayCmd::TogglePin),
        "pin:1" | "pin:true" => Some(OverlayCmd::SetPinned(true)),
        "pin:0" | "pin:false" => Some(OverlayCmd::SetPinned(false)),
        "drawer_open" => Some(OverlayCmd::SetExpanded(true)),
        "drawer_close" => Some(OverlayCmd::SetExpanded(false)),
        "toggle_fit" => Some(OverlayCmd::ToggleFitExpand),
        "reset_zoom" => Some(OverlayCmd::ResetZoom),
        "sync_state" => Some(OverlayCmd::SyncState),
        "close" => Some(OverlayCmd::Close),
        _ => {
            if let Some(rest) = trimmed.strip_prefix("zoom:") {
                let factor = rest.trim().parse::<f64>().ok()?;
                if factor.is_finite() {
                    return Some(OverlayCmd::SetZoom(factor.clamp(0.5, 1.5)));
                }
            } else if let Some(rest) = trimmed.strip_prefix("viewport:") {
                let mut parts = rest.split(':');
                let phys_w = parts.next()?.trim().parse::<u32>().ok()?;
                let phys_h = parts.next()?.trim().parse::<u32>().ok()?;
                let rotation = parts
                    .next()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .unwrap_or(0);
                if phys_w > 0 && phys_h > 0 {
                    return Some(OverlayCmd::SetViewport {
                        phys_w,
                        phys_h,
                        rotation,
                    });
                }
            }
            None
        }
    }
}

/// Refined B ("X-Ray Frame Droid") brand emblem as a raw 64x64 RGBA8888 pixel buffer,
/// rasterized from `docs/assets/droiddom-logo.svg` (zero image-decoder dependencies).
const DROIDDOM_ICON_RGBA: &[u8] = include_bytes!("../docs/assets/droiddom-icon-64.rgba");

/// Builds the native window/taskbar brand icon; `None` only if the embedded buffer is malformed.
fn load_brand_window_icon() -> Option<tao::window::Icon> {
    tao::window::Icon::from_rgba(DROIDDOM_ICON_RGBA.to_vec(), 64, 64).ok()
}

/// Runs a native frameless, per-pixel alpha-transparent desktop floating handset window
/// (zero browser chrome, zero rectangular webpage background).
///
/// - `url_provider`: returns a fresh, single-use deck URL (`http://127.0.0.1:<port>/?boot=<nonce>`)
///   and is invoked exactly ONCE PER WebView build attempt, so a retried attempt never reuses a
///   consumed bootstrap nonce. The URL carries a secret and is never logged here.
/// - `initial_viewport`: `(phys_w, phys_h, rotation)` so already-landscape phones open directly at
///   landscape dimensions with zero portrait flash.
/// - `initial_pinned`: initial always-on-top state loaded from persisted user preferences.
/// - `on_pin_change`: optional callback invoked whenever always-on-top state changes via IPC.
/// - `on_close`: called once when the window exits; receives `user_initiated: bool` (`true` on
///   CloseRequested / IPC `"close"`, `false` on programmatic `OverlayCmd::Shutdown`).
///
/// Returns `Err` (with an OS-specific GUI prerequisite hint) if the native event loop, window or
/// WebView cannot be created, so the caller can fall back to a browser window. On success it
/// never returns (the event loop owns the thread until exit).
pub fn run_transparent_overlay(
    url_provider: Box<dyn Fn() -> String + Send>,
    initial_viewport: (u32, u32, i32),
    initial_pinned: bool,
    shutdown_slot: Arc<Mutex<Option<EventLoopProxy<OverlayCmd>>>>,
    cleanup_marker: PathBuf,
    callbacks: OverlayCallbacks,
) -> Result<(), String> {
    let OverlayCallbacks {
        on_pin_change,
        on_zoom_change,
        on_close,
    } = callbacks;
    let clear_slot = |slot: &Arc<Mutex<Option<EventLoopProxy<OverlayCmd>>>>| {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    };

    gui_session_precheck().map_err(with_prerequisite_hint)?;
    // Reclaim isolated temp profiles orphaned by crashed runs (>24h idle, owner PID gone).
    spawn_orphan_wv2_prune();

    // tao panics (instead of returning an error) when the GUI backend cannot initialize, e.g.
    // `gtk::init()` failing on a host without a usable display; surface that as `Err`.
    let event_loop = match std::panic::catch_unwind(|| {
        EventLoopBuilder::<OverlayCmd>::with_user_event().build()
    }) {
        Ok(el) => el,
        Err(payload) => {
            return Err(with_prerequisite_hint(format!(
                "Failed initializing native GUI event loop: {}",
                panic_payload_message(&*payload)
            )));
        }
    };
    let proxy = event_loop.create_proxy();
    *shutdown_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(proxy.clone());

    let init_w = initial_viewport.0.max(1);
    let init_h = initial_viewport.1.max(1);
    let mut state = OverlayLayoutState {
        phys_w: init_w,
        phys_h: init_h,
        rotation: initial_viewport.2,
        expanded: false,
        zoom: 1.0,
        fit_expanded: false,
        pre_fit_zoom: 1.0,
        pinned: initial_pinned,
        preferred_anchor_x: None,
        expanded_applied_x: None,
        last_zoom: ZoomTelemetry {
            requested_zoom: 1.0,
            effective_zoom: 1.0,
            fit_expanded: false,
            clamped_by_monitor: false,
        },
    };

    let brand_icon = load_brand_window_icon();

    #[allow(unused_mut)]
    let mut wb = WindowBuilder::new()
        .with_title("DroidDOM")
        .with_window_icon(brand_icon.clone())
        .with_inner_size(LogicalSize::new(COMPACT_WIDTH, OVERLAY_HEIGHT))
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_visible(false)
        .with_always_on_top(initial_pinned);

    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        wb = wb
            .with_undecorated_shadow(false)
            .with_taskbar_icon(brand_icon);
    }
    #[cfg(not(target_os = "windows"))]
    drop(brand_icon);

    let window = match wb.build(&event_loop) {
        Ok(w) => w,
        Err(e) => {
            clear_slot(&shutdown_slot);
            return Err(with_prerequisite_hint(format!(
                "Failed creating native overlay window: {}",
                e
            )));
        }
    };

    // Compute exact initial work-area-clamped portrait/landscape geometry before revealing window
    let init_scale = window.scale_factor();
    let (work_area, already_excludes_taskbar) = current_work_area_logical(&window, init_scale);
    let init_geo = compute_overlay_geometry_detailed(
        (state.phys_w, state.phys_h),
        state.expanded,
        state.zoom,
        work_area,
        already_excludes_taskbar,
        None,
        false,
    );
    state.update_zoom_telemetry(init_geo);
    window.set_inner_size(init_geo.rect.size);
    if !is_wayland_session() {
        window.set_outer_position(init_geo.rect.pos);
    }

    let attempts = webview_init_attempts(std::process::id());
    let ((web_context, webview), temp_data_dir) =
        match run_webview_init_attempts(&attempts, |attempt| {
            // Fresh single-use bootstrap URL per attempt; never logged (contains a secret).
            let url = url_provider();
            build_webview_for_attempt(&window, &url, &proxy, attempt)
        }) {
            Ok(ok) => ok,
            Err(err) => {
                clear_slot(&shutdown_slot);
                return Err(with_prerequisite_hint(err));
            }
        };
    drop(url_provider);
    let mut owned_webview = OwnedWebView::new(web_context, webview, temp_data_dir);

    window.set_visible(true);
    let mut suspended = false;
    let mut pending_dpi_clamp = false;
    let mut closing = false;
    let has_on_close = on_close.is_some();
    let mut on_close = on_close;
    let exit_proxy = proxy.clone();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        let begin_async_close = |user_initiated: bool,
                                 closing: &mut bool,
                                 on_close: &mut Option<OnOverlayClose>,
                                 window: &Window,
                                 owned_webview: &mut OwnedWebView,
                                 control_flow: &mut ControlFlow| {
            if *closing {
                return;
            }
            *closing = true;
            window.set_visible(false);
            if let Some(cb) = on_close.take() {
                let wake = exit_proxy.clone();
                // Run shutdown/display-restore drain OFF the Tao GUI thread so closing during
                // an active upload or ADB RPC never freezes the Windows message loop (`X-BUG-P1-07`).
                if thread::Builder::new()
                    .name("droiddom-overlay-close".into())
                    .spawn(move || {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            cb(user_initiated);
                        }));
                        let _ = wake.send_event(OverlayCmd::ExitReady);
                    })
                    .is_err()
                {
                    if !has_on_close && !cleanup_marker.as_os_str().is_empty() {
                        let _ = std::fs::remove_file(&cleanup_marker);
                    }
                    owned_webview.close_and_cleanup();
                    *control_flow = ControlFlow::Exit;
                }
            } else {
                if !has_on_close && !cleanup_marker.as_os_str().is_empty() {
                    let _ = std::fs::remove_file(&cleanup_marker);
                }
                owned_webview.close_and_cleanup();
                *control_flow = ControlFlow::Exit;
            }
        };

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                begin_async_close(
                    true,
                    &mut closing,
                    &mut on_close,
                    &window,
                    &mut owned_webview,
                    control_flow,
                );
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(PhysicalSize { width, height }),
                ..
            } => {
                if !closing && let Some(wv) = owned_webview.as_ref() {
                    if width == 0 || height == 0 {
                        set_webview_suspended(wv, &mut suspended, true);
                    } else {
                        set_webview_suspended(wv, &mut suspended, false);
                    }
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } if !closing => {
                window.request_user_attention(None);
                if let Some(wv) = owned_webview.as_ref() {
                    set_webview_suspended(wv, &mut suspended, false);
                }
            }
            Event::WindowEvent {
                event:
                    WindowEvent::ScaleFactorChanged {
                        scale_factor,
                        new_inner_size,
                    },
                ..
            } => {
                // P1-36 / X-P2-03: lay out against the NEW monitor's work area using `**new_inner_size`
                // (not the stale pre-DPI `window.inner_size()`) and clear stale drawer anchor.
                state.clear_drawer_anchor();
                let scale = sanitize_scale(scale_factor);
                let (work_area, already_excludes_taskbar) =
                    current_work_area_logical(&window, scale);
                let old_rect =
                    window_logical_rect_from_physical_size(&window, *new_inner_size, scale);
                let res = dpi_change_geometry_detailed(
                    &state,
                    work_area,
                    already_excludes_taskbar,
                    old_rect,
                );
                state.update_zoom_telemetry(res);
                *new_inner_size = res.rect.size.to_physical(scale);
                pending_dpi_clamp = true;
            }
            Event::MainEventsCleared if pending_dpi_clamp => {
                pending_dpi_clamp = false;
                if !closing {
                    apply_dpi_clamp(&window, &mut state);
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
            }
            Event::UserEvent(cmd) => match cmd {
                OverlayCmd::ExitReady => {
                    if !has_on_close && !cleanup_marker.as_os_str().is_empty() {
                        let _ = std::fs::remove_file(&cleanup_marker);
                    }
                    owned_webview.close_and_cleanup();
                    *control_flow = ControlFlow::Exit;
                }
                _ if closing => {}
                OverlayCmd::Drag => {
                    state.clear_drawer_anchor();
                    let _ = window.drag_window();
                }
                OverlayCmd::Minimize => {
                    if let Some(wv) = owned_webview.as_ref() {
                        set_webview_suspended(wv, &mut suspended, true);
                    }
                    window.set_minimized(true);
                }
                OverlayCmd::TogglePin => {
                    state.pinned = !state.pinned;
                    window.set_always_on_top(state.pinned);
                    if let Some(ref cb) = on_pin_change {
                        cb(state.pinned);
                    }
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
                OverlayCmd::SetPinned(pinned) => {
                    let changed = state.pinned != pinned;
                    state.pinned = pinned;
                    window.set_always_on_top(state.pinned);
                    if changed && let Some(ref cb) = on_pin_change {
                        cb(state.pinned);
                    }
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
                OverlayCmd::ApplyPinned(pinned) => {
                    state.pinned = pinned;
                    window.set_always_on_top(state.pinned);
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
                OverlayCmd::SetExpanded(expanded) => {
                    if state.expanded != expanded {
                        let was_expanded = state.expanded;
                        state.expanded = expanded;
                        apply_layout(&window, &mut state, false, was_expanded);
                        if let Some(wv) = owned_webview.as_ref() {
                            sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                        }
                    }
                }
                OverlayCmd::SetViewport {
                    phys_w,
                    phys_h,
                    rotation,
                } => {
                    if phys_w == 0 || phys_h == 0 {
                        return;
                    }
                    let changed = state.phys_w != phys_w
                        || state.phys_h != phys_h
                        || state.rotation != rotation;
                    if changed {
                        let aspect_changed = (state.phys_w > state.phys_h) != (phys_w > phys_h)
                            || state.phys_w != phys_w
                            || state.phys_h != phys_h;
                        state.phys_w = phys_w;
                        state.phys_h = phys_h;
                        state.rotation = rotation;
                        if aspect_changed {
                            let expanded = state.expanded;
                            apply_layout(&window, &mut state, true, expanded);
                            if let Some(wv) = owned_webview.as_ref() {
                                sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                            }
                        }
                    }
                }
                OverlayCmd::SetZoom(factor) => {
                    let clamped = factor.clamp(0.5, 1.5);
                    if (state.zoom - clamped).abs() > 0.005 {
                        state.zoom = clamped;
                        state.fit_expanded = clamped >= FIT_EXPAND_ZOOM - 0.05;
                        let expanded = state.expanded;
                        apply_layout(&window, &mut state, false, expanded);
                    }
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
                OverlayCmd::ToggleFitExpand => {
                    if apply_toggle_fit_expand(&mut state) {
                        let expanded = state.expanded;
                        apply_layout(&window, &mut state, false, expanded);
                    }
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
                OverlayCmd::ResetZoom => {
                    if apply_reset_zoom(&mut state) {
                        let expanded = state.expanded;
                        apply_layout(&window, &mut state, false, expanded);
                    }
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
                OverlayCmd::SyncState => {
                    if let Some(wv) = owned_webview.as_ref() {
                        sync_js_overlay_state(wv, &state, on_zoom_change.as_deref());
                    }
                }
                OverlayCmd::Attention => {
                    window.set_minimized(false);
                    window.set_visible(true);
                    if let Some(wv) = owned_webview.as_ref() {
                        set_webview_suspended(wv, &mut suspended, false);
                    }
                    if !state.pinned {
                        // Brief top-most pulse ensures Windows brings background/minimized windows forward reliably.
                        window.set_always_on_top(true);
                        window.set_always_on_top(false);
                    }
                    window.set_focus();
                    window.request_user_attention(Some(UserAttentionType::Critical));
                }
                OverlayCmd::Close => {
                    begin_async_close(
                        true,
                        &mut closing,
                        &mut on_close,
                        &window,
                        &mut owned_webview,
                        control_flow,
                    );
                }
                OverlayCmd::Shutdown => {
                    begin_async_close(
                        false,
                        &mut closing,
                        &mut on_close,
                        &window,
                        &mut owned_webview,
                        control_flow,
                    );
                }
            },
            Event::LoopDestroyed => {
                owned_webview.close_and_cleanup();
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_window_icon_is_valid_64x64_rgba_with_transparent_corners() {
        assert_eq!(DROIDDOM_ICON_RGBA.len(), 64 * 64 * 4);
        assert!(load_brand_window_icon().is_some());
        // Squircle tile: fully transparent outside the rounded corners, opaque at the center.
        let alpha = |x: usize, y: usize| DROIDDOM_ICON_RGBA[(y * 64 + x) * 4 + 3];
        for (x, y) in [(0, 0), (63, 0), (0, 63), (63, 63)] {
            assert_eq!(alpha(x, y), 0, "corner ({x},{y}) must be transparent");
        }
        assert_eq!(alpha(32, 32), 255);
    }

    #[test]
    fn portrait_fits_above_taskbar_on_1080p_at_125_percent_and_1366x768() {
        // 1920x1080 @ 125% Windows scaling => 1536x864 logical (~816 usable above taskbar)
        let r125 = compute_overlay_geometry(
            (1080, 2400),
            false,
            1.0,
            LogicalRect::new(
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(1536.0, 864.0),
            ),
            None,
            false,
        );
        assert!(
            r125.size.height <= 816.0,
            "height {} clipped on 1080p@125%",
            r125.size.height
        );
        assert!(r125.pos.y + r125.size.height <= 864.0 * 0.96 + 1.0);
        assert!(r125.pos.x >= 0.0 && r125.pos.x + r125.size.width <= 1536.0);

        // 1366x768 @ 100% => ~728 usable above taskbar
        let r768 = compute_overlay_geometry(
            (1080, 2400),
            false,
            1.0,
            LogicalRect::new(
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(1366.0, 768.0),
            ),
            None,
            false,
        );
        assert!(
            r768.size.height <= 728.0,
            "height {} clipped on 1366x768",
            r768.size.height
        );
        assert!(r768.pos.y + r768.size.height <= 768.0 * 0.96 + 1.0);
        assert!(r768.pos.x >= 0.0 && r768.pos.x + r768.size.width <= 1366.0);
    }

    #[test]
    fn landscape_geometry_is_wide_and_center_anchored_on_rotation() {
        let mon = LogicalRect::new(
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(1920.0, 1080.0),
        );
        let prev = LogicalRect::new(
            LogicalPosition::new(700.0, 100.0),
            LogicalSize::new(430.0, 860.0),
        );
        let old_center_x = prev.pos.x + prev.size.width * 0.5;
        let old_center_y = prev.pos.y + prev.size.height * 0.5;

        let next = compute_overlay_geometry((2400, 1080), false, 1.0, mon, Some(prev), true);
        assert!(
            next.size.width > next.size.height,
            "landscape window should be wider than tall: {:?}",
            next.size
        );
        let new_center_x = next.pos.x + next.size.width * 0.5;
        let new_center_y = next.pos.y + next.size.height * 0.5;
        assert!((new_center_x - old_center_x).abs() <= 2.0);
        assert!((new_center_y - old_center_y).abs() <= 2.0);
    }

    #[test]
    fn drawer_expansion_near_right_edge_shifts_left_smoothly() {
        let mon = LogicalRect::new(
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(1920.0, 1080.0),
        );
        let compact = LogicalRect::new(
            LogicalPosition::new(1480.0, 100.0),
            LogicalSize::new(428.0, 864.0),
        );

        let expanded = compute_overlay_geometry((1080, 2400), true, 1.0, mon, Some(compact), false);
        assert!(expanded.size.width > compact.size.width);
        assert!(
            expanded.pos.x < compact.pos.x,
            "expected window to shift left from {} when expanding near right edge, got {}",
            compact.pos.x,
            expanded.pos.x
        );
        assert!(
            expanded.pos.x + expanded.size.width <= mon.size.width + 1.0,
            "drawer extended off right edge: {} + {} > {}",
            expanded.pos.x,
            expanded.size.width,
            mon.size.width
        );
    }

    #[test]
    fn zoom_presets_and_secondary_monitor_clamping() {
        let mon = LogicalRect::new(
            LogicalPosition::new(-1920.0, 50.0),
            LogicalSize::new(1920.0, 1080.0),
        );

        let r075 = compute_overlay_geometry((1080, 2400), false, 0.75, mon, None, false);
        let r100 = compute_overlay_geometry((1080, 2400), false, 1.0, mon, None, false);
        let r125 = compute_overlay_geometry((1080, 2400), false, 1.25, mon, None, false);
        assert!(r075.size.height < r100.size.height);
        assert!(r100.size.height <= r125.size.height);
        assert!(r125.pos.x >= mon.pos.x);
        assert!(r125.pos.x + r125.size.width <= mon.pos.x + mon.size.width + 1.0);
        assert!(r125.pos.y >= mon.pos.y);
    }

    #[test]
    fn ipc_command_parser_handles_viewport_and_zoom() {
        assert!(matches!(parse_ipc_command("drag"), Some(OverlayCmd::Drag)));
        assert!(matches!(
            parse_ipc_command("zoom:1.25"),
            Some(OverlayCmd::SetZoom(z)) if (z - 1.25).abs() < 1e-6
        ));
        assert!(matches!(
            parse_ipc_command("viewport:2400:1080:1"),
            Some(OverlayCmd::SetViewport {
                phys_w: 2400,
                phys_h: 1080,
                rotation: 1
            })
        ));
        assert!(matches!(
            parse_ipc_command("toggle_fit"),
            Some(OverlayCmd::ToggleFitExpand)
        ));
        assert!(matches!(
            parse_ipc_command("reset_zoom"),
            Some(OverlayCmd::ResetZoom)
        ));
        assert!(parse_ipc_command("viewport:0:1080:1").is_none());
    }

    #[test]
    fn toggle_fit_expand_and_reset_zoom_stay_clamped_inside_monitor() {
        let mut st = OverlayLayoutState {
            phys_w: 1080,
            phys_h: 2400,
            rotation: 0,
            expanded: false,
            zoom: 1.0,
            fit_expanded: false,
            pre_fit_zoom: 1.0,
            pinned: true,
            preferred_anchor_x: None,
            expanded_applied_x: None,
            last_zoom: ZoomTelemetry {
                requested_zoom: 1.0,
                effective_zoom: 1.0,
                fit_expanded: false,
                clamped_by_monitor: false,
            },
        };

        assert!(apply_toggle_fit_expand(&mut st));
        assert!(st.fit_expanded);
        assert!((st.zoom - FIT_EXPAND_ZOOM).abs() < 1e-6);

        // Monitor clamping on small 1366x768 laptop and 2560x1440 monitor near bottom-right corner
        for mon in [
            LogicalRect::new(
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(1366.0, 768.0),
            ),
            LogicalRect::new(
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(2560.0, 1440.0),
            ),
            LogicalRect::new(
                LogicalPosition::new(-1920.0, 0.0),
                LogicalSize::new(1920.0, 1080.0),
            ),
        ] {
            let corner_prev = LogicalRect::new(
                LogicalPosition::new(
                    mon.pos.x + mon.size.width - 360.0,
                    mon.pos.y + mon.size.height - 600.0,
                ),
                LogicalSize::new(360.0, 600.0),
            );
            let fit_rect = compute_overlay_geometry(
                (st.phys_w, st.phys_h),
                true,
                st.zoom,
                mon,
                Some(corner_prev),
                false,
            );
            assert!(fit_rect.pos.x >= mon.pos.x - 0.5);
            assert!(fit_rect.pos.y >= mon.pos.y - 0.5);
            assert!(fit_rect.pos.x + fit_rect.size.width <= mon.pos.x + mon.size.width + 1.0);
            assert!(
                fit_rect.pos.y + fit_rect.size.height <= mon.pos.y + mon.size.height * 0.96 + 1.0
            );
        }

        // Second toggle restores previous zoom cleanly
        assert!(apply_toggle_fit_expand(&mut st));
        assert!(!st.fit_expanded);
        assert!((st.zoom - 1.0).abs() < 1e-6);

        // Reset zoom resets from arbitrary zoom back to 1.0
        st.zoom = 0.75;
        assert!(apply_reset_zoom(&mut st));
        assert!((st.zoom - 1.0).abs() < 1e-6);
        assert!(!apply_reset_zoom(&mut st));
    }

    #[test]
    fn webview_three_step_plan_and_temp_dir_recovery_cleanup() {
        let test_pid = std::process::id().wrapping_mul(31).wrapping_add(777);
        let attempts = webview_init_attempts(test_pid);
        assert_eq!(attempts.len(), 3);

        // Attempt 1: shared persistent profile with GPU args (never deleted on exit)
        assert!(attempts[0].use_gpu_args);
        assert!(!attempts[0].cleanup_on_exit);
        assert_eq!(attempts[0].data_dir, webview_data_dir());

        // Attempt 2: isolated unique temp dir with GPU args (cleaned up on exit)
        assert!(attempts[1].use_gpu_args);
        assert!(attempts[1].cleanup_on_exit);
        assert_eq!(
            attempts[1].data_dir.parent(),
            Some(env::temp_dir().as_path())
        );
        let name1 = attempts[1].data_dir.file_name().unwrap().to_str().unwrap();
        assert!(name1.starts_with(&format!("droiddom-wv2-{}-", test_pid)));

        // Attempt 3: isolated unique safe temp dir with default args (cleaned up on exit)
        assert!(!attempts[2].use_gpu_args);
        assert!(attempts[2].cleanup_on_exit);
        assert_eq!(
            attempts[2].data_dir.parent(),
            Some(env::temp_dir().as_path())
        );
        let name2 = attempts[2].data_dir.file_name().unwrap().to_str().unwrap();
        assert!(name2.starts_with(&format!("droiddom-wv2-{}-", test_pid)));
        assert_ne!(attempts[1].data_dir, attempts[2].data_dir);

        // Case 1: Attempt 1 succeeds -> no temp dir scheduled for cleanup
        let (v1, c1) = run_webview_init_attempts(&attempts, |a| {
            assert!(a.use_gpu_args);
            Ok("ok-1")
        })
        .unwrap();
        assert_eq!(v1, "ok-1");
        assert!(c1.is_none());

        // Case 2: Attempt 1 fails (profile lock) -> Attempt 2 recovers with isolated per-PID dir
        let mut seen = 0usize;
        let (v2, c2) = run_webview_init_attempts(&attempts, |a| {
            seen += 1;
            if seen == 1 {
                Err("shared profile locked".into())
            } else {
                std::fs::create_dir_all(&a.data_dir).unwrap();
                Ok("ok-2")
            }
        })
        .unwrap();
        assert_eq!(v2, "ok-2");
        assert_eq!(c2.as_deref(), Some(attempts[1].data_dir.as_path()));
        cleanup_temp_webview_dir(&attempts[1].data_dir);
        assert!(!attempts[1].data_dir.exists());

        // Case 3: Attempts 1 & 2 fail -> Attempt 2's failed temp dir is cleaned immediately and
        // Attempt 3 recovers with safe default args
        let mut seen3 = 0usize;
        let (v3, c3) = run_webview_init_attempts(&attempts, |a| {
            seen3 += 1;
            if seen3 <= 2 {
                if a.cleanup_on_exit {
                    std::fs::create_dir_all(a.data_dir.join("EBWebView")).unwrap();
                    std::fs::write(a.data_dir.join("EBWebView").join("lock.tmp"), b"x").unwrap();
                }
                Err(format!("fail-{}", seen3))
            } else {
                assert!(!a.use_gpu_args);
                std::fs::create_dir_all(&a.data_dir).unwrap();
                Ok("ok-3")
            }
        })
        .unwrap();
        assert_eq!(v3, "ok-3");
        assert!(!attempts[1].data_dir.exists());
        assert_eq!(c3.as_deref(), Some(attempts[2].data_dir.as_path()));
        cleanup_temp_webview_dir(&attempts[2].data_dir);
        assert!(!attempts[2].data_dir.exists());

        // Case 4: All 3 fail -> error summarizes all 3 attempts and cleans up temp dirs
        let err = run_webview_init_attempts::<(), _>(&attempts, |a| {
            if a.cleanup_on_exit {
                std::fs::create_dir_all(&a.data_dir).unwrap();
            }
            Err(format!("err-{}", a.label))
        })
        .unwrap_err();
        assert!(err.contains("attempt 1/3"));
        assert!(err.contains("attempt 2/3"));
        assert!(err.contains("attempt 3/3"));
        assert!(!attempts[1].data_dir.exists());
        assert!(!attempts[2].data_dir.exists());
    }

    fn portrait_state(expanded: bool) -> OverlayLayoutState {
        OverlayLayoutState {
            phys_w: 1080,
            phys_h: 2400,
            rotation: 0,
            expanded,
            zoom: 1.0,
            fit_expanded: false,
            pre_fit_zoom: 1.0,
            pinned: false,
            preferred_anchor_x: None,
            expanded_applied_x: None,
            last_zoom: ZoomTelemetry {
                requested_zoom: 1.0,
                effective_zoom: 1.0,
                fit_expanded: false,
                clamped_by_monitor: false,
            },
        }
    }

    fn assert_inside(r: LogicalRect, area: LogicalRect, ctx: &str) {
        let eps = 0.01;
        assert!(r.size.width >= 1.0 && r.size.height >= 1.0, "{ctx}: {r:?}");
        assert!(r.pos.x >= area.pos.x - eps, "{ctx}: left {r:?} vs {area:?}");
        assert!(r.pos.y >= area.pos.y - eps, "{ctx}: top {r:?} vs {area:?}");
        assert!(
            r.pos.x + r.size.width <= area.pos.x + area.size.width + eps,
            "{ctx}: right {r:?} vs {area:?}"
        );
        assert!(
            r.pos.y + r.size.height <= area.pos.y + area.size.height + eps,
            "{ctx}: bottom {r:?} vs {area:?}"
        );
    }

    #[test]
    fn work_area_excludes_taskbar_and_converts_to_logical() {
        // 1366x768 @125% with a 40px (physical) bottom taskbar: rcWork = (0,0,1366,728)
        let work = physical_work_area_to_logical((0, 0, 1366, 728), 1.25).unwrap();
        assert!((work.size.width - 1092.8).abs() < 1e-9);
        assert!((work.size.height - 582.4).abs() < 1e-9);
        let full_h_logical = 768.0 / 1.25;
        let r = compute_overlay_geometry((1080, 2400), false, 1.0, work, None, false);
        assert_inside(r, work, "1366x768@125% bottom taskbar");
        assert!(
            r.pos.y + r.size.height <= full_h_logical - 32.0 + 0.01,
            "window overlaps taskbar: {r:?}"
        );

        // Left-docked taskbar (48px) on 1080p @100%: never placed under the taskbar
        let left = physical_work_area_to_logical((48, 0, 1920, 1080), 1.0).unwrap();
        for expanded in [false, true] {
            let prev = LogicalRect::new(
                LogicalPosition::new(0.0, 10.0),
                LogicalSize::new(400.0, 800.0),
            );
            let r = compute_overlay_geometry((1080, 2400), expanded, 1.25, left, Some(prev), false);
            assert_inside(r, left, "left taskbar");
            assert!(r.pos.x >= 48.0);
        }

        // Degenerate / invalid rects are rejected; invalid scale falls back to 1.0
        assert!(physical_work_area_to_logical((10, 10, 10, 500), 1.0).is_none());
        assert!(physical_work_area_to_logical((0, 500, 800, 400), 1.0).is_none());
        let s = physical_work_area_to_logical((0, 0, 800, 600), f64::NAN).unwrap();
        assert_eq!((s.size.width, s.size.height), (800.0, 600.0));
    }

    #[test]
    fn dpi_change_clamps_position_and_size_inside_work_area() {
        // Window moved from a 1080p@100% screen onto a 1366x768@125% laptop (taskbar excluded).
        let laptop = physical_work_area_to_logical((0, 0, 1366, 728), 1.25).unwrap();
        let stale = LogicalRect::new(
            LogicalPosition::new(900.0, 300.0),
            LogicalSize::new(736.0, 898.0),
        );
        for expanded in [false, true] {
            let r = dpi_change_geometry(&portrait_state(expanded), laptop, Some(stale));
            assert_inside(r, laptop, "1366x768@125%");
            assert!(r.size.height <= laptop.size.height);
        }

        // Secondary monitor left of / above primary (negative origin) at 150%.
        let secondary = physical_work_area_to_logical((-2560, -200, 0, 1240), 1.5).unwrap();
        assert!(secondary.pos.x < 0.0 && secondary.pos.y < 0.0);
        for prev in [
            // hanging off the right edge into the primary monitor
            LogicalRect::new(
                LogicalPosition::new(-100.0, 700.0),
                LogicalSize::new(736.0, 898.0),
            ),
            // beyond the top-left corner
            LogicalRect::new(
                LogicalPosition::new(-5000.0, -900.0),
                LogicalSize::new(456.0, 898.0),
            ),
        ] {
            for expanded in [false, true] {
                let r = dpi_change_geometry(&portrait_state(expanded), secondary, Some(prev));
                assert_inside(r, secondary, "secondary negative origin");
            }
        }

        // The raw clamp also shrinks oversize rects and pins them to the area origin.
        let big = LogicalRect::new(
            LogicalPosition::new(5000.0, 5000.0),
            LogicalSize::new(4000.0, 3000.0),
        );
        let c = clamp_rect_to_area(big, laptop);
        assert_inside(c, laptop, "oversize clamp");
        assert_eq!((c.pos.x, c.pos.y), (0.0, 0.0));
    }

    #[test]
    fn tiny_screens_below_480x360_still_fit() {
        for (w, h) in [(400.0, 300.0), (320.0, 240.0), (479.0, 359.0)] {
            let area = LogicalRect::new(LogicalPosition::new(-50.0, 20.0), LogicalSize::new(w, h));
            for (vp, expanded) in [((1080, 2400), false), ((2400, 1080), true)] {
                let r = compute_overlay_geometry(vp, expanded, 1.5, area, None, false);
                assert_inside(r, area, &format!("{w}x{h}"));
            }
        }
        // Non-finite areas still fall back to the 1920x1080 default instead of panicking.
        let bogus = LogicalRect::new(
            LogicalPosition::new(f64::NAN, 0.0),
            LogicalSize::new(f64::NAN, -1.0),
        );
        let r = compute_overlay_geometry((1080, 2400), false, 1.0, bogus, None, false);
        assert!(r.pos.x.is_finite() && r.pos.y.is_finite());
        assert!(r.size.width <= DEFAULT_MON_W && r.size.height <= DEFAULT_MON_H);
    }

    #[test]
    fn wv2_dir_names_are_unique_and_parseable() {
        let pid = 4242;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..256 {
            let name = unique_wv2_dir_name(pid);
            let suffix = name.strip_prefix("droiddom-wv2-4242-").unwrap();
            assert_eq!(suffix.len(), 16);
            assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(parse_wv2_dir_pid(&name), Some(pid));
            assert!(seen.insert(name), "duplicate temp profile name");
        }
        assert_eq!(parse_wv2_dir_pid("droiddom-webview2-77-safe"), Some(77));
        assert_eq!(parse_wv2_dir_pid("droiddom-webview2-77"), Some(77));
        // Shared non-Windows primary profile and foreign dirs never match.
        assert_eq!(parse_wv2_dir_pid("droiddom-webview2"), None);
        assert_eq!(parse_wv2_dir_pid("droiddom-wv2-"), None);
        assert_eq!(parse_wv2_dir_pid("droiddom-wv2-abc-1234"), None);
        assert_eq!(parse_wv2_dir_pid("other-wv2-1-ff"), None);
    }

    #[test]
    fn orphan_wv2_prune_filters_by_age_owner_and_liveness() {
        let day = Duration::from_secs(24 * 60 * 60);
        let dead = |_pid: u32| false;
        let alive = |_pid: u32| true;
        let me = 1000;
        assert!(is_orphan_wv2_dir("droiddom-wv2-7-aa", Some(day), me, &dead));
        assert!(!is_orphan_wv2_dir(
            "droiddom-wv2-7-aa",
            Some(day - Duration::from_secs(1)),
            me,
            &dead
        ));
        assert!(!is_orphan_wv2_dir("droiddom-wv2-7-aa", None, me, &dead));
        assert!(!is_orphan_wv2_dir(
            "droiddom-wv2-7-aa",
            Some(day * 3),
            me,
            &alive
        ));
        assert!(!is_orphan_wv2_dir(
            "droiddom-wv2-1000-aa",
            Some(day * 3),
            me,
            &dead
        ));
        assert!(!is_orphan_wv2_dir(
            "droiddom-webview2",
            Some(day * 3),
            me,
            &dead
        ));

        // Real directory walk with injected ages/liveness.
        let root = env::temp_dir().join(format!(
            "droiddom-overlay-prune-test-{}-{}",
            std::process::id(),
            random_hex_suffix()
        ));
        let dirs = [
            ("droiddom-wv2-11-0000000000000001", true), // old, owner dead -> pruned
            ("droiddom-wv2-11-0000000000000002", false), // fresh -> kept
            ("droiddom-wv2-22-0000000000000003", false), // old, owner alive -> kept
            ("droiddom-wv2-1000-0000000000000004", false), // current pid -> kept
            ("droiddom-webview2-11-safe", true),        // legacy, old, dead -> pruned
            ("droiddom-webview2", false),               // shared profile -> kept
            ("unrelated-dir", false),                   // foreign -> kept
        ];
        for (name, _) in dirs {
            std::fs::create_dir_all(root.join(name).join("EBWebView")).unwrap();
        }
        let age_of = |p: &Path| -> Option<Duration> {
            let name = p.file_name()?.to_str()?;
            Some(if name.ends_with("0002") {
                Duration::from_secs(60)
            } else {
                day * 2
            })
        };
        let pid_alive = |pid: u32| pid == 22;
        let removed = prune_orphan_wv2_dirs_with(&root, me, &age_of, &pid_alive);
        assert_eq!(removed.len(), 2, "removed: {removed:?}");
        for (name, should_prune) in dirs {
            assert_eq!(!root.join(name).exists(), should_prune, "{name}");
        }
        let _ = std::fs::remove_dir_all(&root);

        // dir_idle_age on a freshly written tree is small (well below the 24h threshold).
        let fresh = env::temp_dir().join(unique_wv2_dir_name(me));
        std::fs::create_dir_all(fresh.join("EBWebView")).unwrap();
        std::fs::write(fresh.join("EBWebView").join("Local State"), b"{}").unwrap();
        let age = dir_idle_age(&fresh).unwrap();
        assert!(age < Duration::from_secs(3600), "age {age:?}");
        assert!(cleanup_temp_webview_dir(&fresh));
        assert!(!fresh.exists());
    }

    #[test]
    fn prerequisite_hint_is_actionable() {
        let msg = with_prerequisite_hint("boom");
        assert!(msg.starts_with("boom. "));
        #[cfg(target_os = "windows")]
        assert!(msg.contains("WebView2 Runtime"));
        #[cfg(target_os = "linux")]
        {
            assert!(msg.contains("webkit2gtk-4.1"));
            assert!(msg.contains("X11") && msg.contains("Wayland"));
        }
    }

    #[test]
    fn preferred_anchor_x_restores_right_docked_position_after_drawer_close() {
        let mon = LogicalRect::new(
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(1920.0, 1080.0),
        );
        let compact = LogicalRect::new(
            LogicalPosition::new(1480.0, 100.0),
            LogicalSize::new(428.0, 864.0),
        );
        let mut preferred_anchor_x = None;
        let mut expanded_applied_x = None;

        // Open drawer: captures preferred_anchor_x = 1480, shifts left to fit monitor
        let open_input = resolve_drawer_anchor_rect(
            Some(compact),
            &mut preferred_anchor_x,
            &mut expanded_applied_x,
            false,
            true,
        );
        assert_eq!(preferred_anchor_x, Some(1480.0));
        let expanded = compute_overlay_geometry_detailed(
            (1080, 2400),
            true,
            1.0,
            mon,
            true,
            open_input,
            false,
        )
        .rect;
        expanded_applied_x = Some(expanded.pos.x);
        assert!(expanded.pos.x < 1480.0);

        // Close drawer without dragging: snaps back to preferred_anchor_x (1480.0)
        let close_input = resolve_drawer_anchor_rect(
            Some(expanded),
            &mut preferred_anchor_x,
            &mut expanded_applied_x,
            true,
            false,
        );
        let restored = compute_overlay_geometry_detailed(
            (1080, 2400),
            false,
            1.0,
            mon,
            true,
            close_input,
            false,
        )
        .rect;
        assert!(
            (restored.pos.x - 1480.0).abs() <= 1.0,
            "expected right-docked anchor 1480.0 to be restored, got {}",
            restored.pos.x
        );
        assert!(preferred_anchor_x.is_none());

        // If the user drags the window while the drawer is open, closing preserves the new position
        let open_input2 = resolve_drawer_anchor_rect(
            Some(compact),
            &mut preferred_anchor_x,
            &mut expanded_applied_x,
            false,
            true,
        );
        let expanded2 = compute_overlay_geometry_detailed(
            (1080, 2400),
            true,
            1.0,
            mon,
            true,
            open_input2,
            false,
        )
        .rect;
        expanded_applied_x = Some(expanded2.pos.x);
        let dragged =
            LogicalRect::new(LogicalPosition::new(320.0, expanded2.pos.y), expanded2.size);
        let close_after_drag = resolve_drawer_anchor_rect(
            Some(dragged),
            &mut preferred_anchor_x,
            &mut expanded_applied_x,
            true,
            false,
        );
        let closed_dragged = compute_overlay_geometry_detailed(
            (1080, 2400),
            false,
            1.0,
            mon,
            true,
            close_after_drag,
            false,
        )
        .rect;
        assert!(
            (closed_dragged.pos.x - 320.0).abs() <= 1.0,
            "expected dragged position 320.0 to be preserved, got {}",
            closed_dragged.pos.x
        );
    }

    #[test]
    fn win32_already_excludes_taskbar_avoids_double_bottom_deduction_and_reports_zoom_clamping() {
        // 1920x1080 @125% where Win32 rcWork already removed the 40px taskbar -> 1536x832 logical
        let work = physical_work_area_to_logical((0, 0, 1920, 1040), 1.25).unwrap();
        let near_bottom = LogicalRect::new(
            LogicalPosition::new(1000.0, 600.0),
            LogicalSize::new(400.0, 500.0),
        );
        let with_rc_work = compute_overlay_geometry_detailed(
            (1080, 2400),
            false,
            0.75,
            work,
            true,
            Some(near_bottom),
            false,
        );
        let with_full_bounds = compute_overlay_geometry_detailed(
            (1080, 2400),
            false,
            0.75,
            work,
            false,
            Some(near_bottom),
            false,
        );
        assert_inside(with_rc_work.rect, work, "rcWork already excludes taskbar");
        // Without double 4% deduction, a window placed near the bottom can reach the full rcWork bottom
        let rc_bottom = with_rc_work.rect.pos.y + with_rc_work.rect.size.height;
        let full_bottom = with_full_bounds.rect.pos.y + with_full_bounds.rect.size.height;
        assert!(
            rc_bottom > full_bottom + 10.0,
            "expected already_excludes_taskbar=true ({rc_bottom}) to allow reaching closer to rcWork bottom than 0.96 fallback ({full_bottom})"
        );
        assert!(!with_rc_work.clamped_by_monitor);

        // Requesting 1.35x on 1080p@125% clamps by monitor height and reports clamped_by_monitor=true
        let clamped_135 =
            compute_overlay_geometry_detailed((1080, 2400), false, 1.35, work, true, None, false);
        assert!(clamped_135.clamped_by_monitor);
        assert!(clamped_135.effective_zoom < 1.25);

        // Requesting 1.35x on a tall 2560x1440 monitor is NOT clamped
        let big = LogicalRect::new(
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(2560.0, 1400.0),
        );
        let unclamped_135 =
            compute_overlay_geometry_detailed((1080, 2400), false, 1.35, big, true, None, false);
        assert!(!unclamped_135.clamped_by_monitor);
        assert!((unclamped_135.effective_zoom - 1.35).abs() < 0.02);
    }

    #[test]
    fn webview_data_dir_is_user_private() {
        let dir = webview_data_dir();
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(dir, crate::adb::private_state_dir().join("webview"));
            assert_ne!(dir, env::temp_dir().join("droiddom-webview2"));
        }
        #[cfg(target_os = "windows")]
        {
            assert!(dir.ends_with("webview2"));
        }
    }
}
