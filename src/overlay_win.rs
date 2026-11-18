use std::sync::{Arc, Mutex};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

#[derive(Debug, Clone)]
pub enum OverlayCmd {
    Drag,
    Minimize,
    TogglePin,
    SetExpanded(bool),
    Close,
}

pub const COMPACT_WIDTH: f64 = 456.0;
pub const EXPANDED_WIDTH: f64 = 736.0;
pub const OVERLAY_HEIGHT: f64 = 884.0;

/// Runs a native frameless, per-pixel alpha-transparent desktop floating handset window
/// (zero browser chrome, zero rectangular webpage background).
pub fn run_transparent_overlay(
    url: &str,
    shutdown_slot: Arc<Mutex<Option<EventLoopProxy<OverlayCmd>>>>,
    cleanup_marker: std::path::PathBuf,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<OverlayCmd>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    *shutdown_slot.lock().unwrap() = Some(proxy.clone());

    #[allow(unused_mut)]
    let mut wb = WindowBuilder::new()
        .with_title("DroidDOM")
        .with_inner_size(LogicalSize::new(COMPACT_WIDTH, OVERLAY_HEIGHT))
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_visible(true)
        .with_always_on_top(false);

    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        wb = wb.with_undecorated_shadow(false);
    }

    let window = wb
        .build(&event_loop)
        .map_err(|e| format!("Failed creating native overlay window: {}", e))?;

    let ipc_proxy = proxy.clone();
    let _webview = WebViewBuilder::new()
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_url(url)
        .with_ipc_handler(move |req| match req.body().trim() {
            "drag" => {
                let _ = ipc_proxy.send_event(OverlayCmd::Drag);
            }
            "minimize" => {
                let _ = ipc_proxy.send_event(OverlayCmd::Minimize);
            }
            "toggle_pin" => {
                let _ = ipc_proxy.send_event(OverlayCmd::TogglePin);
            }
            "drawer_open" => {
                let _ = ipc_proxy.send_event(OverlayCmd::SetExpanded(true));
            }
            "drawer_close" => {
                let _ = ipc_proxy.send_event(OverlayCmd::SetExpanded(false));
            }
            "close" => {
                let _ = ipc_proxy.send_event(OverlayCmd::Close);
            }
            _ => {}
        })
        .build(&window)
        .map_err(|e| format!("Failed initializing transparent WebView2 overlay: {}", e))?;

    window.set_visible(true);
    let mut pinned = false;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let _ = std::fs::remove_file(&cleanup_marker);
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(cmd) => match cmd {
                OverlayCmd::Drag => {
                    let _ = window.drag_window();
                }
                OverlayCmd::Minimize => {
                    window.set_minimized(true);
                }
                OverlayCmd::TogglePin => {
                    pinned = !pinned;
                    window.set_always_on_top(pinned);
                }
                OverlayCmd::SetExpanded(expanded) => {
                    let w = if expanded {
                        EXPANDED_WIDTH
                    } else {
                        COMPACT_WIDTH
                    };
                    window.set_inner_size(LogicalSize::new(w, OVERLAY_HEIGHT));
                }
                OverlayCmd::Close => {
                    let _ = std::fs::remove_file(&cleanup_marker);
                    *control_flow = ControlFlow::Exit;
                }
            },
            _ => {}
        }
    });
}
