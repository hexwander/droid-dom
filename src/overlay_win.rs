use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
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
pub const OVERLAY_HEIGHT: f64 = 884.0;

const BASE_CHROME_W: f64 = 104.0;
const DRAWER_CHROME_W: f64 = 276.0;
const BASE_CHROME_H: f64 = 144.0;
const DEFAULT_MON_W: f64 = 1920.0;
const DEFAULT_MON_H: f64 = 1080.0;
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

/// Computes aspect-preserving, monitor-clamped native overlay position and logical size
/// for both portrait and landscape orientations, zoom presets, and drawer expansion.
///
/// Guarantees:
/// - Fits cleanly within the monitor's usable work area (never clips bottom Take Over/Resume bar
///   below the taskbar on 1080p@125% or 1366x768 displays).
/// - On orientation change: center-anchors around the previous window center.
/// - On drawer expansion near the right monitor edge: shifts smoothly left so the drawer stays
///   100% on-screen.
pub fn compute_overlay_geometry(
    viewport: (u32, u32),
    expanded: bool,
    zoom: f64,
    monitor: LogicalRect,
    old_rect: Option<LogicalRect>,
    is_orientation_change: bool,
) -> LogicalRect {
    let pw = viewport.0.max(1) as f64;
    let ph = viewport.1.max(1) as f64;
    let zoom_clamped = if zoom.is_finite() {
        zoom.clamp(0.5, 1.5)
    } else {
        1.0
    };

    let mon_pos = monitor.pos;
    let mon_w = if monitor.size.width.is_finite() && monitor.size.width >= 480.0 {
        monitor.size.width
    } else {
        DEFAULT_MON_W
    };
    let mon_h = if monitor.size.height.is_finite() && monitor.size.height >= 360.0 {
        monitor.size.height
    } else {
        DEFAULT_MON_H
    };

    // Reserve headroom for OS taskbar/dock and subtle breathing margin around transparent window
    let avail_w = (mon_w * 0.92).max(320.0);
    let avail_h = (mon_h * 0.90).max(280.0);

    let chrome_w = BASE_CHROME_W + if expanded { DRAWER_CHROME_W } else { 0.0 };
    let chrome_h = BASE_CHROME_H;

    let is_landscape = pw > ph;
    let base_max_w = (if is_landscape { 740.0 } else { 380.0 }) * zoom_clamped;
    let base_max_h = (if is_landscape { 460.0 } else { 720.0 }) * zoom_clamped;

    let max_screen_w = (avail_w - chrome_w).max(180.0).min(base_max_w);
    let max_screen_h = (avail_h - chrome_h).max(160.0).min(base_max_h);

    let aspect = pw / ph;
    let mut screen_h = max_screen_h;
    let mut screen_w = screen_h * aspect;
    if screen_w > max_screen_w {
        screen_w = max_screen_w;
        screen_h = screen_w / aspect;
    }

    let min_content_w = if is_landscape { 340.0 } else { 270.0 };
    let win_w = (screen_w.max(min_content_w) + chrome_w)
        .ceil()
        .min(avail_w.max(320.0));
    let win_h = (screen_h + chrome_h).ceil().min(avail_h.max(280.0));

    let (raw_x, raw_y) = match old_rect {
        Some(prev) if is_orientation_change => (
            prev.pos.x + (prev.size.width - win_w) * 0.5,
            prev.pos.y + (prev.size.height - win_h) * 0.5,
        ),
        Some(prev) => (prev.pos.x, prev.pos.y),
        None => {
            // Place cleanly toward right-center so an IDE on the left stays unobstructed
            let x = mon_pos.x + ((mon_w - win_w) * 0.84).max(12.0);
            let y = mon_pos.y + ((mon_h * 0.94 - win_h) * 0.5).max(12.0);
            (x, y)
        }
    };

    let min_x = mon_pos.x;
    let max_x = (mon_pos.x + mon_w - win_w).max(min_x);
    let min_y = mon_pos.y;
    // Keep bottom strictly above typical taskbar (~4% of monitor height)
    let max_y = (mon_pos.y + mon_h * 0.96 - win_h).max(min_y);

    let clamped_x = raw_x.clamp(min_x, max_x).round();
    let clamped_y = raw_y.clamp(min_y, max_y).round();

    LogicalRect::new(
        LogicalPosition::new(clamped_x, clamped_y),
        LogicalSize::new(win_w, win_h),
    )
}

fn webview_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let dir = env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("droiddom").join("webview2"))
        .unwrap_or_else(|| env::temp_dir().join("droiddom-webview2"));
    #[cfg(not(target_os = "windows"))]
    let dir = env::temp_dir().join("droiddom-webview2");

    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn current_monitor_logical_rect(window: &Window) -> LogicalRect {
    if let Some(mon) = window
        .current_monitor()
        .or_else(|| window.primary_monitor())
    {
        let scale = mon.scale_factor().max(0.5);
        let pos = mon.position().to_logical::<f64>(scale);
        let size = mon.size().to_logical::<f64>(scale);
        return LogicalRect::new(pos, size);
    }
    LogicalRect::new(
        LogicalPosition::new(0.0, 0.0),
        LogicalSize::new(DEFAULT_MON_W, DEFAULT_MON_H),
    )
}

fn current_window_logical_rect(window: &Window) -> Option<LogicalRect> {
    let scale = window.scale_factor().max(0.5);
    let pos = window.outer_position().ok()?.to_logical::<f64>(scale);
    let size = window.inner_size().to_logical::<f64>(scale);
    if size.width < 10.0 || size.height < 10.0 {
        return None;
    }
    Some(LogicalRect::new(pos, size))
}

fn apply_layout(window: &Window, state: &OverlayLayoutState, is_orientation_change: bool) {
    let monitor = current_monitor_logical_rect(window);
    let old_rect = current_window_logical_rect(window);
    let next = compute_overlay_geometry(
        (state.phys_w, state.phys_h),
        state.expanded,
        state.zoom,
        monitor,
        old_rect,
        is_orientation_change,
    );
    window.set_inner_size(next.size);
    window.set_outer_position(next.pos);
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

fn sync_js_overlay_state(webview: &WebView, state: &OverlayLayoutState) {
    let _ = webview.evaluate_script(&format!(
        "window.__setPinnedState?.({});window.__setZoomState?.({:.2});",
        state.pinned, state.zoom
    ));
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

/// Runs a native frameless, per-pixel alpha-transparent desktop floating handset window
/// (zero browser chrome, zero rectangular webpage background).
///
/// - `initial_viewport`: `(phys_w, phys_h, rotation)` so already-landscape phones open directly at
///   landscape dimensions with zero portrait flash.
/// - `initial_pinned`: initial always-on-top state loaded from persisted user preferences.
/// - `on_pin_change`: optional callback invoked whenever always-on-top state changes via IPC.
/// - `on_close`: called once when the window exits; receives `user_initiated: bool` (`true` on
///   CloseRequested / IPC `"close"`, `false` on programmatic `OverlayCmd::Shutdown`).
pub fn run_transparent_overlay(
    url: &str,
    initial_viewport: (u32, u32, i32),
    initial_pinned: bool,
    shutdown_slot: Arc<Mutex<Option<EventLoopProxy<OverlayCmd>>>>,
    cleanup_marker: PathBuf,
    on_pin_change: Option<Box<dyn Fn(bool) + Send>>,
    on_close: Option<Box<dyn FnOnce(bool) + Send>>,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<OverlayCmd>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    *shutdown_slot.lock().unwrap() = Some(proxy.clone());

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
    };

    #[allow(unused_mut)]
    let mut wb = WindowBuilder::new()
        .with_title("DroidDOM")
        .with_inner_size(LogicalSize::new(COMPACT_WIDTH, OVERLAY_HEIGHT))
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_visible(false)
        .with_always_on_top(initial_pinned);

    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        wb = wb.with_undecorated_shadow(false);
    }

    let window = wb
        .build(&event_loop)
        .map_err(|e| format!("Failed creating native overlay window: {}", e))?;

    // Compute exact initial monitor-clamped portrait/landscape geometry before revealing window
    let monitor = current_monitor_logical_rect(&window);
    let init_rect = compute_overlay_geometry(
        (state.phys_w, state.phys_h),
        state.expanded,
        state.zoom,
        monitor,
        None,
        false,
    );
    window.set_inner_size(init_rect.size);
    window.set_outer_position(init_rect.pos);

    let mut web_context = WebContext::new(Some(webview_data_dir()));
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
        builder = builder
            .with_additional_browser_args(
                "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
                 --enable-gpu-rasterization --enable-zero-copy \
                 --disable-background-networking --disable-component-update \
                 --disable-sync --disable-extensions --disable-speech-api",
            )
            .with_default_context_menus(false)
            .with_browser_accelerator_keys(false);
    }

    let webview = builder
        .build(&window)
        .map_err(|e| format!("Failed initializing transparent WebView2 overlay: {}", e))?;

    window.set_visible(true);
    let mut suspended = false;
    let has_on_close = on_close.is_some();
    let mut on_close = on_close;

    event_loop.run(move |event, _, control_flow| {
        let _keep_context = &web_context;
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if let Some(cb) = on_close.take() {
                    cb(true);
                }
                if !has_on_close && !cleanup_marker.as_os_str().is_empty() {
                    let _ = std::fs::remove_file(&cleanup_marker);
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(PhysicalSize { width, height }),
                ..
            } => {
                if width == 0 || height == 0 {
                    set_webview_suspended(&webview, &mut suspended, true);
                } else {
                    set_webview_suspended(&webview, &mut suspended, false);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => {
                window.request_user_attention(None);
                set_webview_suspended(&webview, &mut suspended, false);
            }
            Event::WindowEvent {
                event:
                    WindowEvent::ScaleFactorChanged {
                        scale_factor,
                        new_inner_size,
                    },
                ..
            } => {
                let monitor = current_monitor_logical_rect(&window);
                let old_rect = current_window_logical_rect(&window);
                let next = compute_overlay_geometry(
                    (state.phys_w, state.phys_h),
                    state.expanded,
                    state.zoom,
                    monitor,
                    old_rect,
                    false,
                );
                *new_inner_size = next.size.to_physical(scale_factor.max(0.5));
            }
            Event::UserEvent(cmd) => match cmd {
                OverlayCmd::Drag => {
                    let _ = window.drag_window();
                }
                OverlayCmd::Minimize => {
                    set_webview_suspended(&webview, &mut suspended, true);
                    window.set_minimized(true);
                }
                OverlayCmd::TogglePin => {
                    state.pinned = !state.pinned;
                    window.set_always_on_top(state.pinned);
                    if let Some(ref cb) = on_pin_change {
                        cb(state.pinned);
                    }
                    sync_js_overlay_state(&webview, &state);
                }
                OverlayCmd::SetPinned(pinned) => {
                    let changed = state.pinned != pinned;
                    state.pinned = pinned;
                    window.set_always_on_top(state.pinned);
                    if changed && let Some(ref cb) = on_pin_change {
                        cb(state.pinned);
                    }
                    sync_js_overlay_state(&webview, &state);
                }
                OverlayCmd::SetExpanded(expanded) => {
                    if state.expanded != expanded {
                        state.expanded = expanded;
                        apply_layout(&window, &state, false);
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
                            apply_layout(&window, &state, true);
                        }
                    }
                }
                OverlayCmd::SetZoom(factor) => {
                    let clamped = factor.clamp(0.5, 1.5);
                    if (state.zoom - clamped).abs() > 0.005 {
                        state.zoom = clamped;
                        state.fit_expanded = clamped >= FIT_EXPAND_ZOOM - 0.05;
                        apply_layout(&window, &state, false);
                    }
                    sync_js_overlay_state(&webview, &state);
                }
                OverlayCmd::ToggleFitExpand => {
                    if apply_toggle_fit_expand(&mut state) {
                        apply_layout(&window, &state, false);
                    }
                    sync_js_overlay_state(&webview, &state);
                }
                OverlayCmd::ResetZoom => {
                    if apply_reset_zoom(&mut state) {
                        apply_layout(&window, &state, false);
                    }
                    sync_js_overlay_state(&webview, &state);
                }
                OverlayCmd::SyncState => {
                    sync_js_overlay_state(&webview, &state);
                }
                OverlayCmd::Attention => {
                    window.set_minimized(false);
                    window.set_visible(true);
                    set_webview_suspended(&webview, &mut suspended, false);
                    if !state.pinned {
                        // Brief top-most pulse ensures Windows brings background/minimized windows forward reliably.
                        window.set_always_on_top(true);
                        window.set_always_on_top(false);
                    }
                    window.set_focus();
                    window.request_user_attention(Some(UserAttentionType::Critical));
                }
                OverlayCmd::Close => {
                    if let Some(cb) = on_close.take() {
                        cb(true);
                    }
                    if !has_on_close && !cleanup_marker.as_os_str().is_empty() {
                        let _ = std::fs::remove_file(&cleanup_marker);
                    }
                    *control_flow = ControlFlow::Exit;
                }
                OverlayCmd::Shutdown => {
                    if let Some(cb) = on_close.take() {
                        cb(false);
                    }
                    if !has_on_close && !cleanup_marker.as_os_str().is_empty() {
                        let _ = std::fs::remove_file(&cleanup_marker);
                    }
                    *control_flow = ControlFlow::Exit;
                }
            },
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
