mod adb;
mod adb_ops;
mod cdp;
mod compiler;
mod connect;
mod fleet;
mod live;
mod mcp;
mod overlay_win;
mod skill_doc;

use adb::{
    DaemonClient, PrivilegeMode, apply_oem_fleet_tuning, atomic_write_file, probe_root_flavor,
    resolve_serial, state_cache_path_for_scope, stop_daemon, validate_serial,
};
use clap::{Parser, Subcommand};
use compiler::{
    CdpAttachment, PersistedSessionState, RawSnapshot, compile_semantic_dom, compute_diff,
};
use live::UiMode;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "droiddom",
    version = env!("CARGO_PKG_VERSION"),
    about = "Sub-10ms Android semantic DOM bridge, transparent 60fps H.264 desktop overlay, and MCP server (API 29-37)"
)]
struct Cli {
    /// Target ADB device serial (required when multiple online devices are attached; or set DROIDDOM_SERIAL)
    #[arg(short, long, global = true)]
    serial: Option<String>,

    /// Privilege tier for resident app_process daemon (auto detects adb-root / Magisk / KSU / APatch / shell)
    #[arg(short, long, value_enum, default_value_t = PrivilegeMode::Auto, global = true)]
    privilege: PrivilegeMode,

    /// Execution mode: `auto` (default), `headless` (zero-UI mode), or `visual` (opens 60fps desktop overlay)
    #[arg(long, value_enum, default_value_t = UiMode::Auto, global = true)]
    mode: UiMode,

    /// Shorthand for `--mode visual`: stream actions onto the 60fps desktop overlay
    #[arg(long, global = true, conflicts_with = "headless")]
    visual: bool,

    /// Shorthand for `--mode headless`: strict zero-UI mode for pure sub-10ms execution
    #[arg(long, global = true, conflicts_with = "visual")]
    headless: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Switch or inspect persistent execution mode (`headless` vs `visual`)
    Mode {
        #[command(subcommand)]
        action: ModeCmd,
    },

    /// Run 60fps H.264 transparent desktop overlay in foreground
    Live {
        /// Local HTTP/WebSocket port for the overlay server (0 = isolated per-device ephemeral port)
        #[arg(long, default_value_t = 0)]
        port: u16,

        /// Do not auto-open the standalone overlay window
        #[arg(long)]
        no_open: bool,

        /// Do not auto-wake sleeping display on startup
        #[arg(long)]
        no_wake: bool,

        /// Optional parent process ID; overlay shuts down cleanly when parent exits
        #[arg(long, hide = true)]
        parent_pid: Option<u32>,
    },

    /// Print the embedded SKILL.md guide for coding agents
    Skill,

    /// Configure DroidDOM (SKILL.md + MCP) for installed coding agents
    Connect {
        /// Target agent (`status`, `snippet`, `claude-code`, `codex`, `kimi-code`, `grok`, `opencode`, `cc-switch`, `cursor`, `windsurf`, `claude-desktop`, `antigravity`, `openclaw`, `all`)
        #[arg(default_value = "status")]
        target: String,

        /// Preview changes without modifying config files
        #[arg(long)]
        dry_run: bool,
    },

    /// Launch an Android package, component, URL, Settings alias (`settings`, `wifi`, `display`, `about`), or app keyword
    Open {
        /// URL (`https://...`), Settings alias, package name (`com.android.chrome`), component, or app keyword
        target: String,

        /// Pointer intent label shown in visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Pause agent execution and hand control to the human operator
    Handoff {
        /// Message displayed to the human operator (e.g. CAPTCHA / 2FA / Payment)
        #[arg(default_value = "Manual verification needed - click Resume when done")]
        reason: String,

        /// Optional overlay port override
        #[arg(long)]
        port: Option<u16>,

        /// Block until the human operator resumes agent control
        #[arg(long)]
        wait: bool,

        /// Maximum wait time in seconds when `--wait` is set (clamped to 5..=1800)
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },

    /// Resume agent execution after human takeover or handoff
    Resume {
        /// Optional status note displayed in the control bar
        #[arg(default_value = "Agent control restored")]
        reason: String,

        /// Optional overlay port override
        #[arg(long)]
        port: Option<u16>,
    },

    /// Inspect Android 10-17 framework capabilities, ROM security flags, multi-display IDs, and optionally apply fleet tuning
    Doctor {
        /// Apply non-destructive OEM & Android 12-17 PhantomProcessKiller tuning (requires Root)
        #[arg(long)]
        fix_oem: bool,
    },

    /// Capture instant Z-order-culled semantic @ref DOM (Native + Compose + Flutter + WebView AXTree + optional CDP)
    Snapshot {
        /// Output only semantic delta against the previous snapshot
        #[arg(long)]
        diff: bool,

        /// Splice live WebView / Browser DOM over Chrome DevTools Protocol abstract Unix sockets
        #[arg(long)]
        cdp: bool,

        /// Automatically wake sleeping display & dismiss non-PIN swipe lockscreen before capture
        #[arg(long)]
        wake: bool,

        /// Target specific display ID (for foldables / external screens)
        #[arg(long)]
        display: Option<i32>,

        /// Include individual soft-keyboard IME key nodes (collapsed by default)
        #[arg(long)]
        include_ime: bool,

        /// Output raw JSON from on-device agent (still refreshes the CLI @ref cache)
        #[arg(long)]
        raw_json: bool,
    },

    /// Inspect and interact directly with live WebView / Chromium / XWeb CDP sockets
    Webview {
        #[command(subcommand)]
        action: WebviewCmd,
    },

    /// Fast ADB device list with USB/Wi-Fi transport, state, model, and Android version (no daemon spawn)
    Devices {
        /// Emit machine-readable JSON array of ADB device details
        #[arg(long)]
        json: bool,
    },

    /// Parallel multi-device Android fleet orchestration & compatibility matrix tools
    Fleet {
        #[command(subcommand)]
        action: FleetCmd,
    },

    /// Wake up sleeping display and dismiss swipe keyguard (if no PIN is set)
    Wake,

    /// Toggle physical display power while keeping mirror/DOM active (`off` = Screen-Off Mirroring, `on` = restore display)
    ScreenPower {
        /// Physical display power mode: `off` or `on`
        #[arg(value_name = "MODE")]
        state: String,
    },

    /// Rotate or lock phone screen orientation (`toggle`, `0`, `90`, `180`, `270`, or `auto`)
    Rotate {
        /// Orientation mode: `toggle` (90 deg clockwise), `0`, `90`, `180`, `270`, or `auto`
        #[arg(value_name = "MODE", default_value = "toggle")]
        orientation: String,
    },

    /// Click an @ref element (Native Binder performAction, Flutter virtual node, or CDP CSS selector)
    Click {
        target: String,
        #[arg(long)]
        long: bool,
        /// Intent badge shown next to the AI pointer in Visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Inject instant UTF-8 text (preserving newlines) into any @ref input
    Type {
        target: String,
        text: String,
        /// Clear existing text before inserting
        #[arg(long)]
        clear: bool,
        /// Send Enter key after inserting text
        #[arg(long)]
        submit: bool,
        /// Intent badge shown next to the AI pointer in Visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Scroll a scrollable @ref container (`down`, `up`, `left`, `right`, `forward`, or `backward`)
    Scroll {
        target: String,
        #[arg(default_value = "down")]
        direction: String,
        /// Intent badge shown next to the AI pointer in Visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Tap raw physical screen pixel coordinates directly
    Tap {
        x: f32,
        y: f32,
        #[arg(long)]
        label: Option<String>,
    },

    /// Perform smooth swipe gesture in raw physical pixel coordinates (duration clamped 30..=5000ms)
    Swipe {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        #[arg(default_value_t = 260)]
        duration_ms: u32,
        #[arg(long)]
        label: Option<String>,
    },

    /// Send Android KeyEvent integer or named key (`enter`, `back`, `home`, `recents`, `del`, `esc`, `tab`, `space`, `up`, `down`, `left`, `right`)
    Key {
        keycode: String,
        #[arg(long)]
        label: Option<String>,
    },

    /// Run live hardware A/B benchmark: DroidDOM Resident Daemon vs legacy `adb shell uiautomator dump`
    Bench {
        #[arg(short, long, default_value_t = 5)]
        iterations: usize,

        /// Allow stopping the resident daemon even if a Live Deck or handoff session is active
        #[arg(long)]
        force: bool,
    },

    /// Stop the resident on-device daemon, close any background Visual Mirror, and clean up ADB forwards
    Stop,

    /// Capture instant in-memory SurfaceFlinger screenshot (~40ms, reports physical/image/scale/rotation metadata)
    Screenshot {
        /// Optional output path (.jpg or .png); defaults to temp file
        output: Option<PathBuf>,
        /// Max width in pixels (0 = full physical resolution; default 720 for fast VLM reading)
        #[arg(long, default_value_t = 720)]
        max_width: i32,
        /// JPEG quality (30-100)
        #[arg(long, default_value_t = 82)]
        quality: i32,
        /// Force lossless PNG output
        #[arg(long)]
        png: bool,
    },

    /// Read or write Android system clipboard in <5ms (supports UTF-8 Chinese, URLs, 2FA & share codes)
    Clipboard {
        #[command(subcommand)]
        action: ClipboardCmd,
    },

    /// Package & application lifecycle manager (`list`, `current`, `info`, `stop`, `clear`, `install`, `uninstall`)
    App {
        #[command(subcommand)]
        action: AppCmd,
    },

    /// Push, pull, list, or delete files on Android (auto-refreshes Gallery MediaScanner for images/videos!)
    File {
        #[command(subcommand)]
        action: FileCmd,
    },

    /// 1-click Wireless ADB manager (`enable` USB->Wi-Fi, `pair`, `connect`, `disconnect`, `ip`)
    Wifi {
        #[command(subcommand)]
        action: WifiCmd,
    },

    /// System controls & diagnostics (`notifications`, `quick-settings`, `collapse`, `logcat`, `prop`, `shell`)
    Sys {
        #[command(subcommand)]
        action: SysCmd,
    },

    /// Start Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio (supports `--headless` or `--visual`)
    Mcp {
        /// Optional fixed overlay port override (default: 0 = isolated per-device ephemeral port)
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Subcommand)]
enum ClipboardCmd {
    /// Read current primary clipboard text from the phone
    Get,
    /// Write UTF-8 text directly into the phone's clipboard
    Set { text: String },
}

#[derive(Subcommand)]
enum AppCmd {
    /// List installed packages (3rd-party by default; pass `--all` or `--system`)
    List {
        /// Optional keyword filter (e.g. `tencent`, `browser`, `taobao`)
        filter: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        system: bool,
    },
    /// Show the current foreground package and Activity
    Current,
    /// Show version, APK path, UID, and targetSdk of a package
    Info { pkg: String },
    /// Force-stop a running or frozen application (`am force-stop`)
    Stop { pkg: String },
    /// Wipe ALL application data, logins, and local storage (`pm clear`)
    Clear { pkg: String },
    /// Install an APK (`adb install -r -g`)
    Install { apk_path: String },
    /// Uninstall a package
    Uninstall {
        pkg: String,
        #[arg(long)]
        keep_data: bool,
    },
}

#[derive(Subcommand)]
enum FileCmd {
    /// Push local file to phone (defaults to `/sdcard/Pictures/` & auto-refreshes Gallery MediaScanner for media!)
    Push {
        local: String,
        remote: Option<String>,
    },
    /// Pull remote file from phone to local machine
    Pull {
        remote: String,
        local: Option<String>,
    },
    /// List files in a remote directory on the phone
    Ls {
        #[arg(default_value = "/sdcard/Download")]
        remote_dir: String,
    },
    /// Remove a file or directory on the phone
    Rm { remote_path: String },
}

#[derive(Subcommand)]
enum WifiCmd {
    /// Auto-detect phone Wi-Fi IP, enable `adb tcpip`, and connect wirelessly in 1 step
    Enable {
        #[arg(long, default_value_t = 5555)]
        port: u16,
    },
    /// Pair Android 11+ Wireless Debugging (use the PAIRING `ip:port` + 6-digit code shown in "Pair device with pairing code", then run `wifi connect` with the main Wireless Debugging `ip:port`)
    Pair { host_port: String, code: String },
    /// Connect to wireless ADB endpoint (use the main Wireless Debugging `ip:port`, which differs from the pairing port)
    Connect { host_port: String },
    /// Disconnect a specific wireless ADB endpoint (or pass `--all` to disconnect all wireless devices)
    Disconnect {
        /// Target wireless ADB endpoint (`ip:port` or mDNS serial; defaults to wireless `-s <serial>` if provided)
        host_port: Option<String>,
        /// Explicitly disconnect ALL wireless ADB devices
        #[arg(long, conflicts_with = "host_port")]
        all: bool,
    },
    /// Print the phone's current Wi-Fi IPv4 address
    Ip,
}

#[derive(Subcommand)]
enum SysCmd {
    /// Expand notification shade (`cmd statusbar expand-notifications`) to read SMS/push notifications
    Notifications,
    /// Expand Quick Settings tiles (`cmd statusbar expand-settings`)
    QuickSettings,
    /// Collapse notification shade / Quick Settings
    Collapse,
    /// Dump recent logcat lines or crash stacktraces (non-blocking)
    Logcat {
        #[arg(short = 'n', long, default_value_t = 80)]
        lines: usize,
        /// Dump only crash buffer (`-b crash`)
        #[arg(long)]
        crash: bool,
        /// Filter by running package PID
        #[arg(long)]
        pkg: Option<String>,
    },
    /// Read Android system property (`getprop`)
    Prop { key: Option<String> },
    /// Run a bounded non-interactive `adb shell` command (15s timeout)
    Shell { command: String },
}

#[derive(Subcommand)]
enum ModeCmd {
    /// Pure Headless Agent Mode: stops any background Visual Mirror (0% video/GPU cost) while keeping <15ms DOM daemon hot
    Headless,

    /// Visual Agent Mode: spawns detached 60fps desktop mirror so every subsequent CLI/MCP call animates live
    Visual {
        /// Local HTTP/WebSocket port (0 = isolated per-device ephemeral port)
        #[arg(long, default_value_t = 0)]
        port: u16,

        /// Start the background visual server without popping open a window
        #[arg(long)]
        no_open: bool,
    },

    /// Show current session mode (`HEADLESS` vs `VISUAL`), control gate state, and warm ping RTT
    Status,
}

#[derive(Subcommand)]
enum WebviewCmd {
    List,
    Dom {
        socket: String,
        #[arg(default_value_t = 0)]
        page: usize,
    },
    Eval {
        socket: String,
        expression: String,
        #[arg(default_value_t = 0)]
        page: usize,
    },
}

#[derive(Subcommand)]
enum FleetCmd {
    List {
        #[arg(long)]
        fix_oem: bool,
        /// Emit machine-readable JSON array of device statuses
        #[arg(long)]
        json: bool,
    },
    StopAll,
    CompatReport {
        #[arg(long, default_value = "compat-matrix")]
        dir: PathBuf,
    },
}

fn resolve_ui_mode(cli: &Cli) -> Result<UiMode, String> {
    if cli.visual && cli.headless {
        return Err("Contradictory flags: cannot combine `--visual` and `--headless`.".into());
    }
    if cli.visual && cli.mode == UiMode::Headless {
        return Err(
            "Contradictory flags: cannot combine `--visual` with `--mode headless`.".into(),
        );
    }
    if cli.headless && cli.mode == UiMode::Visual {
        return Err(
            "Contradictory flags: cannot combine `--headless` with `--mode visual`.".into(),
        );
    }
    if cli.visual {
        Ok(UiMode::Visual)
    } else if cli.headless {
        Ok(UiMode::Headless)
    } else {
        Ok(cli.mode)
    }
}

fn prepare_ui_gate(
    serial: &str,
    privilege: PrivilegeMode,
    ui_mode: UiMode,
    check_gate: bool,
) -> Result<(), String> {
    if ui_mode == UiMode::Visual
        && let Err(err) = live::ensure_background_visual_deck_with_parent(
            Some(serial),
            privilege,
            0,
            true,
            None,
            false,
        )
        && !err.to_ascii_lowercase().contains("dismissed")
    {
        eprintln!(
            "[DroidDOM] Visual Deck unavailable for {} ({}); continuing headless.",
            serial, err
        );
    }
    if check_gate {
        live::enforce_live_control_gate(serial)?;
    }
    Ok(())
}

fn dispatch_telemetry(serial: &str, ui_mode: UiMode, event: Value) {
    if ui_mode != UiMode::Headless {
        live::emit_live_telemetry(serial, event);
    }
}

fn parse_ref_id(s: &str) -> Result<usize, String> {
    let trimmed = s
        .trim()
        .trim_start_matches('@')
        .trim_start_matches('r')
        .trim_start_matches('#');
    trimmed.parse::<usize>().map_err(|_| {
        format!(
            "Invalid @ref identifier '{}'. Expected e.g. 3, r3, or \"@3\".",
            s
        )
    })
}

fn load_cached_state(serial: &str) -> Result<PersistedSessionState, String> {
    let p = state_cache_path_for_scope(serial, "cli");
    let raw = fs::read_to_string(&p)
        .map_err(|_| "No snapshot cached yet. Run `droiddom snapshot` first.".to_string())?;
    serde_json::from_str(&raw).map_err(|e| format!("Corrupt state cache: {}", e))
}

fn short_el_desc(prefix: &str, ref_id: usize, raw_label: &str) -> String {
    let clean: String = raw_label.chars().take(24).collect();
    if clean.is_empty() {
        format!("{} @{}", prefix, ref_id)
    } else {
        format!("{} @{} \"{}\"", prefix, ref_id, clean)
    }
}

fn check_cdp_response_ok(resp: &str) -> Result<String, String> {
    if resp.trim_start().starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(resp)
        && v.get("ok").and_then(|b| b.as_bool()) == Some(false)
    {
        let err = v
            .get("error")
            .or_else(|| v.get("err"))
            .and_then(|s| s.as_str())
            .unwrap_or("CDP action failed");
        return Err(err.to_string());
    }
    Ok(resp.to_string())
}

fn has_human_delivery_channel(resp_json: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(resp_json) else {
        return false;
    };
    let Some(arr) = val.get("delivered_via").and_then(|v| v.as_array()) else {
        return false;
    };
    arr.iter()
        .filter_map(|v| v.as_str())
        .any(|ch| !ch.trim().is_empty() && !ch.eq_ignore_ascii_case("none"))
}

fn main() {
    if let Err(err) = run() {
        eprintln!("[DroidDOM Error] {}", err);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let ui_mode = resolve_ui_mode(&cli)?;

    match cli.command {
        Commands::Mode { action } => match action {
            ModeCmd::Headless => {
                let serial = resolve_serial(cli.serial.as_deref())?;
                let stopped_port = live::stop_background_visual_deck(Some(&serial))?;
                // Keep the sub-10ms DOM daemon warm on device
                let _ = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;
                if let Some(p) = stopped_port {
                    println!(
                        "[DroidDOM Mode] Switched {} -> HEADLESS (closed Visual Mirror on :{}, 0% video overhead, <15ms DOM bridge active)",
                        serial, p
                    );
                } else {
                    println!(
                        "[DroidDOM Mode] {} is running in HEADLESS mode (0% video overhead, <15ms DOM bridge active)",
                        serial
                    );
                }
            }
            ModeCmd::Visual { port, no_open } => {
                let serial = resolve_serial(cli.serial.as_deref())?;
                live::clear_user_dismissed_flag(&serial);
                let active_port = live::ensure_background_visual_deck_with_parent(
                    Some(&serial),
                    cli.privilege,
                    port,
                    !no_open,
                    None,
                    true,
                )?;
                println!(
                    "[DroidDOM Mode] Switched {} -> VISUAL (60fps Live Mirror active at http://127.0.0.1:{})",
                    serial, active_port
                );
            }
            ModeCmd::Status => {
                let serial = resolve_serial(cli.serial.as_deref())?;
                let mut client = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;
                let t0 = Instant::now();
                client.ping()?;
                let ping_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let ctrl = live::get_live_control_state(&serial);
                match live::query_visual_deck_url(&serial) {
                    Some(url) => println!(
                        "[DroidDOM Status] Device={} | Mode=VISUAL | Mirror={} | Control={} | WarmPing={:.2}ms",
                        serial, url, ctrl.mode, ping_ms
                    ),
                    None if live::is_user_dismissed(&serial) => println!(
                        "[DroidDOM Status] Device={} | Mode=HEADLESS | Mirror=DISMISSED (run `droiddom mode visual` to reopen) | Control={} | WarmPing={:.2}ms",
                        serial, ctrl.mode, ping_ms
                    ),
                    None => println!(
                        "[DroidDOM Status] Device={} | Mode=HEADLESS (Zero-UI) | Control={} | WarmPing={:.2}ms",
                        serial, ctrl.mode, ping_ms
                    ),
                }
            }
        },

        Commands::Live {
            port,
            no_open,
            no_wake,
            parent_pid,
        } => {
            live::run_live_server_with_parent(
                cli.serial.as_deref(),
                cli.privilege,
                port,
                !no_open,
                !no_wake,
                parent_pid,
            )?;
        }

        Commands::Skill => {
            print!("{}", skill_doc::DROIDDOM_SKILL_GUIDE);
        }

        Commands::Connect { target, dry_run } => {
            let lower = target.trim().to_ascii_lowercase();
            let use_visual = ui_mode == UiMode::Visual;
            if lower == "status" {
                connect::print_connect_status()?;
            } else if lower == "snippet" || lower == "snippets" {
                connect::print_connect_snippets(use_visual);
            } else {
                let agent = connect::AgentTarget::from_str(&lower)?;
                let outcomes = connect::connect_agent_detailed(agent, use_visual, dry_run)?;
                let mut failed = Vec::new();
                for o in &outcomes {
                    for msg in &o.messages {
                        println!("{}", connect::format_connect_message_line(o.target, msg));
                    }
                    if !o.ok {
                        let err = o.error.as_deref().unwrap_or("unknown error");
                        eprintln!("[DroidDOM Connect] ✗ [{}] {}", o.target, err);
                        failed.push(format!("{}: {}", o.target, err));
                    }
                }
                if outcomes.is_empty() {
                    println!(
                        "[DroidDOM Connect] No matching agent directories detected. Supported targets: {}",
                        connect::SUPPORTED_TARGETS_LIST
                    );
                }
                if !failed.is_empty() {
                    return Err(format!(
                        "{} of {} target(s) failed: {}",
                        failed.len(),
                        outcomes.len(),
                        failed.join(" | ")
                    ));
                }
            }
        }

        Commands::Open { target, label } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
            let t0 = Instant::now();
            let out = connect::open_target_on_device(&serial, &target)?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let badge = label.unwrap_or_else(|| format!("Open {}", target));
            dispatch_telemetry(
                &serial,
                ui_mode,
                json!({
                    "op": "open",
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out);
        }

        Commands::Handoff {
            reason,
            port,
            wait,
            timeout,
        } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            if ui_mode == UiMode::Visual {
                let _ = live::ensure_background_visual_deck_with_parent(
                    Some(&serial),
                    cli.privilege,
                    port.unwrap_or(0),
                    true,
                    None,
                    false,
                );
            }
            let resp = live::set_live_control_state(Some(&serial), port, "handoff", &reason)?;
            if !has_human_delivery_channel(&resp) {
                return Err(format!(
                    "Handoff gate set on {}, but no human notification channel (Visual Deck overlay or Android notification) could be reached. Open the overlay (`droiddom -s {} mode visual`) or notify the user directly to run `droiddom -s {} resume`. Raw status: {}",
                    serial, serial, serial, resp
                ));
            }
            println!(
                "[DroidDOM Handoff] Waiting for human operator on {}: {} | {}",
                serial, reason, resp
            );
            if wait {
                let clamped = timeout.clamp(5, 1800);
                let resumed = live::wait_for_handoff_resume(&serial, clamped)?;
                println!(
                    "[DroidDOM Handoff] Resumed on {}: mode={} reason={}",
                    serial, resumed.mode, resumed.reason
                );
            }
        }

        Commands::Resume { reason, port } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            let resp = live::set_live_control_state(Some(&serial), port, "agent", &reason)?;
            println!(
                "[DroidDOM Resume] AI Agent control restored on {}: {}",
                serial, resp
            );
        }

        Commands::Stop => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            let _ = live::stop_background_visual_deck(Some(&serial));
            let s = stop_daemon(Some(&serial))?;
            println!(
                "[DroidDOM] Stopped resident daemon and visual mirror on {}",
                s
            );
        }

        Commands::Mcp { port } => match port {
            Some(p) => mcp::run_mcp_stdio_server_with_port(cli.serial, cli.privilege, ui_mode, p)?,
            None => mcp::run_mcp_stdio_server(cli.serial, cli.privilege, ui_mode)?,
        },

        Commands::Screenshot {
            output,
            max_width,
            quality,
            png,
        } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
            let shot = adb_ops::capture_screenshot(
                Some(&serial),
                cli.privilege,
                output.as_deref(),
                max_width,
                quality,
                png,
            )?;
            let phys_w = if shot.phys_w > 0 {
                shot.phys_w as i64
            } else {
                shot.orig_width
            };
            let phys_h = if shot.phys_h > 0 {
                shot.phys_h as i64
            } else {
                shot.orig_height
            };
            let scale = if phys_w > 0 && shot.width > 0 {
                shot.width as f64 / phys_w as f64
            } else {
                1.0
            };
            println!(
                "[DroidDOM Screenshot] Saved {} | physical: {}x{}, image: {}x{}, scale: {:.3}, rotation: {}, {:.1} ms",
                shot.path.display(),
                phys_w,
                phys_h,
                shot.width,
                shot.height,
                scale,
                shot.rotation,
                shot.elapsed_ms
            );
        }

        Commands::Clipboard { action } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
            match action {
                ClipboardCmd::Get => {
                    println!("{}", adb_ops::clipboard_get(Some(&serial), cli.privilege)?);
                }
                ClipboardCmd::Set { text } => {
                    println!(
                        "{}",
                        adb_ops::clipboard_set(Some(&serial), cli.privilege, &text)?
                    );
                }
            }
        }

        Commands::App { action } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            match action {
                AppCmd::List {
                    filter,
                    all,
                    system,
                } => {
                    let scope = if all {
                        "all"
                    } else if system {
                        "system"
                    } else {
                        "third-party"
                    };
                    println!(
                        "{}",
                        adb_ops::app_list(Some(&serial), scope, filter.as_deref())?
                    );
                }
                AppCmd::Current => println!("{}", adb_ops::app_current(Some(&serial))?),
                AppCmd::Info { pkg } => println!("{}", adb_ops::app_info(Some(&serial), &pkg)?),
                AppCmd::Stop { pkg } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!("{}", adb_ops::app_stop(Some(&serial), &pkg)?);
                }
                AppCmd::Clear { pkg } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!("{}", adb_ops::app_clear(Some(&serial), &pkg)?);
                }
                AppCmd::Install { apk_path } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!("{}", adb_ops::app_install(Some(&serial), &apk_path)?);
                }
                AppCmd::Uninstall { pkg, keep_data } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!(
                        "{}",
                        adb_ops::app_uninstall(Some(&serial), &pkg, keep_data)?
                    );
                }
            }
        }

        Commands::File { action } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            match action {
                FileCmd::Push { local, remote } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!(
                        "{}",
                        adb_ops::file_push(Some(&serial), &local, remote.as_deref())?
                    );
                }
                FileCmd::Pull { remote, local } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!(
                        "{}",
                        adb_ops::file_pull(Some(&serial), &remote, local.as_deref())?
                    );
                }
                FileCmd::Ls { remote_dir } => {
                    println!("{}", adb_ops::file_ls(Some(&serial), &remote_dir)?);
                }
                FileCmd::Rm { remote_path } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!("{}", adb_ops::file_rm(Some(&serial), &remote_path)?);
                }
            }
        }

        Commands::Wifi { action } => match action {
            WifiCmd::Enable { port } => {
                if port == 0 {
                    return Err("Invalid Wi-Fi ADB port 0: must be 1..=65535".into());
                }
                let serial = resolve_serial(cli.serial.as_deref())?;
                prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                println!("{}", adb_ops::wifi_enable_and_connect(Some(&serial), port)?);
            }
            WifiCmd::Pair { host_port, code } => {
                if let Some(s) = cli.serial.as_deref().or(Some(host_port.as_str()))
                    && validate_serial(s).is_ok()
                {
                    live::enforce_live_control_gate(s)?;
                }
                println!("{}", adb_ops::wifi_pair(&host_port, &code)?);
            }
            WifiCmd::Connect { host_port } => {
                if let Some(s) = cli.serial.as_deref().or(Some(host_port.as_str()))
                    && validate_serial(s).is_ok()
                {
                    live::enforce_live_control_gate(s)?;
                }
                println!("{}", adb_ops::wifi_connect(&host_port)?);
            }
            WifiCmd::Disconnect { host_port, all } => {
                let plan = mcp::resolve_wifi_disconnect_plan(
                    host_port.as_deref(),
                    cli.serial.as_deref(),
                    all,
                )?;
                match plan {
                    mcp::WifiDisconnectPlan::Target(target) => {
                        if validate_serial(&target).is_ok() {
                            live::enforce_live_control_gate(&target)?;
                        }
                        if let Some(s) = cli.serial.as_deref()
                            && s != target
                            && validate_serial(s).is_ok()
                        {
                            live::enforce_live_control_gate(s)?;
                        }
                        println!("{}", adb_ops::wifi_disconnect_target(&target)?);
                    }
                    mcp::WifiDisconnectPlan::All => {
                        if let Ok(devs) = adb::list_adb_devices_detailed(false) {
                            for d in devs {
                                if d.transport == "wifi" && validate_serial(&d.serial).is_ok() {
                                    live::enforce_live_control_gate(&d.serial)?;
                                }
                            }
                        } else if let Some(s) = cli.serial.as_deref()
                            && validate_serial(s).is_ok()
                        {
                            live::enforce_live_control_gate(s)?;
                        }
                        println!("{}", adb_ops::wifi_disconnect_all()?);
                    }
                }
            }
            WifiCmd::Ip => {
                let serial = resolve_serial(cli.serial.as_deref())?;
                prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                println!("{}", adb_ops::get_device_wifi_ip(&serial)?);
            }
        },

        Commands::Sys { action } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            match action {
                SysCmd::Notifications => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!(
                        "{}",
                        adb_ops::sys_statusbar(Some(&serial), "notifications")?
                    );
                }
                SysCmd::QuickSettings => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!(
                        "{}",
                        adb_ops::sys_statusbar(Some(&serial), "quick-settings")?
                    );
                }
                SysCmd::Collapse => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!("{}", adb_ops::sys_statusbar(Some(&serial), "collapse")?);
                }
                SysCmd::Logcat { lines, crash, pkg } => {
                    println!(
                        "{}",
                        adb_ops::sys_logcat(Some(&serial), lines, crash, pkg.as_deref())?
                    );
                }
                SysCmd::Prop { key } => {
                    println!("{}", adb_ops::sys_prop(Some(&serial), key.as_deref())?);
                }
                SysCmd::Shell { command } => {
                    prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                    println!("{}", adb_ops::sys_shell(Some(&serial), &command)?);
                }
            }
        }

        Commands::Doctor { fix_oem } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            let flavor = probe_root_flavor(&serial);
            if fix_oem {
                let applied = apply_oem_fleet_tuning(&serial, flavor)?;
                for item in applied {
                    println!("[OEM Fleet Tuner] ✓ {}", item);
                }
            }
            let t0 = Instant::now();
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;
            let info_json = client.request("info")?;
            mcp::check_daemon_action_ok(&info_json, "cli")?;
            let connect_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let t_warm = Instant::now();
            client.ping()?;
            let warm_ping_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
            let active_mode = if live::query_visual_deck_url(&serial).is_some() {
                "VISUAL (60fps Live Mirror Active)"
            } else {
                "HEADLESS (Zero-UI Sub-10ms Bridge)"
            };
            let ctrl = live::get_live_control_state(&serial);

            println!(concat!(
                "=== DroidDOM v",
                env!("CARGO_PKG_VERSION"),
                " Android 10-17 & Multi-ROM Doctor ==="
            ));
            println!("Device Serial   : {}", serial);
            println!("Session Mode    : {} | Control: {}", active_mode, ctrl.mode);
            println!("Privilege Flavor: {}", client.flavor.label());
            println!(
                "Forwarded Port  : 127.0.0.1:{} -> device 127.0.0.1:27918 (+27919 H.264)",
                client.port
            );
            println!(
                "Boot/Connect RTT: {:.2} ms (Warm Socket Ping: {:.2} ms)",
                connect_ms, warm_ping_ms
            );
            println!("Daemon Telemetry: {}", info_json);
        }

        Commands::Devices { json: as_json } => {
            let devices = adb::list_adb_devices_detailed(true)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&devices).map_err(|e| e.to_string())?
                );
            } else if devices.is_empty() {
                println!("No ADB devices attached.");
            } else {
                println!(
                    "| {:<22} | {:<12} | {:<6} | {:<20} | {:<9} | {:<18} |",
                    "Serial", "State", "Link", "Model", "Android", "HW Serial"
                );
                println!(
                    "|{:-<24}|{:-<14}|{:-<8}|{:-<22}|{:-<11}|{:-<20}|",
                    "", "", "", "", "", ""
                );
                for d in &devices {
                    let model = if d.model.is_empty() { "-" } else { &d.model };
                    let ver = if d.android_version.is_empty() {
                        "-"
                    } else {
                        &d.android_version
                    };
                    let hw = if d.hw_serial.is_empty() {
                        "-"
                    } else {
                        &d.hw_serial
                    };
                    println!(
                        "| {:<22} | {:<12} | {:<6} | {:<20} | {:<9} | {:<18} |",
                        d.serial, d.state, d.transport, model, ver, hw
                    );
                }
            }
        }

        Commands::Wake => {
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let resp = client.request("wake")?;
            mcp::check_daemon_action_ok(&resp, "cli")?;
            println!("{}", resp);
        }

        Commands::ScreenPower { state } => {
            let power_mode = mcp::validate_screen_power_mode(&state)?;
            let serial = resolve_serial(cli.serial.as_deref())?;
            prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;
            let t0 = Instant::now();
            let resp = client.request(&format!("screen_power\t{}", power_mode))?;
            mcp::check_daemon_action_ok(&resp, "cli")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            live::emit_live_telemetry(
                &client.serial,
                json!({
                    "type": "display_power",
                    "off": power_mode == "off"
                }),
            );
            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "screen_power",
                    "mode": power_mode,
                    "label": format!("Screen power {}", power_mode),
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", resp);
        }

        Commands::Rotate { orientation } => {
            let rot_mode = mcp::validate_rotate_mode(&orientation)?;
            let serial = resolve_serial(cli.serial.as_deref())?;
            prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
            let mut client = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;
            let t0 = Instant::now();
            let resp = client.request(&format!("rotate\t{}", rot_mode))?;
            mcp::check_daemon_action_ok(&resp, "cli")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "rotate",
                    "mode": rot_mode,
                    "label": format!("Rotate {}", rot_mode),
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", resp);
        }

        Commands::Snapshot {
            diff,
            cdp,
            wake,
            display,
            include_ime,
            raw_json,
        } => {
            let t0 = Instant::now();
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, false)?;

            let disp_val = display.unwrap_or(-1);
            let allow_wake = wake && live::get_live_control_state(&client.serial).mode == "agent";
            let wake_val = if allow_wake { 1 } else { 0 };
            let cmd = format!("snapshot\t{}\t{}", disp_val, wake_val);
            let resp = client.request(&cmd)?;
            let host_rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            mcp::check_daemon_action_ok(&resp, "cli")?;

            let snap: RawSnapshot = serde_json::from_str(&resp)
                .map_err(|e| format!("Failed parsing agent JSON: {} | raw={}", e, resp))?;

            let mut cdp_atts = Vec::new();
            if cdp {
                for ep in &snap.webview_endpoints {
                    if let Ok((page, items)) =
                        cdp::extract_interactive_dom(&client.serial, &ep.socket, 0)
                    {
                        cdp_atts.push(CdpAttachment {
                            socket: ep.socket.clone(),
                            pkg: ep.pkg.clone(),
                            page,
                            items,
                        });
                    }
                }
            }

            let compiled = compile_semantic_dom(&client.serial, &snap, &cdp_atts, include_ime);
            let refs_count = compiled.state.elements.len();
            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "snapshot",
                    "latency_ms": host_rtt_ms,
                    "refs_count": refs_count,
                    "screenW": snap.screen_w,
                    "screenH": snap.screen_h,
                    "rotation": snap.rotation,
                    "epoch": snap.epoch,
                    "label": format!("Captured {} semantic @refs ({})", refs_count, compiled.state.active_pkg)
                }),
            );

            let cache_path = state_cache_path_for_scope(&client.serial, "cli");

            if raw_json {
                if let Ok(serialized) = serde_json::to_string(&compiled.state) {
                    let _ = atomic_write_file(&cache_path, serialized.as_bytes());
                }
                println!("{}", resp);
                return Ok(());
            }

            if diff
                && cache_path.exists()
                && let Ok(prev_raw) = fs::read_to_string(&cache_path)
                && let Ok(prev_state) = serde_json::from_str::<PersistedSessionState>(&prev_raw)
            {
                println!(
                    "{} [host_rtt={:.2}ms]",
                    compute_diff(&prev_state.compact_lines, &compiled.state.compact_lines),
                    host_rtt_ms
                );
                if let Ok(serialized) = serde_json::to_string(&compiled.state) {
                    let _ = atomic_write_file(&cache_path, serialized.as_bytes());
                }
                return Ok(());
            }

            if let Ok(serialized) = serde_json::to_string(&compiled.state) {
                let _ = atomic_write_file(&cache_path, serialized.as_bytes());
            }
            println!("{}", compiled.compact_text);
            println!(
                "[Stats: host_rtt={:.2}ms | est_tokens=~{}]",
                host_rtt_ms, compiled.estimated_tokens
            );
        }

        Commands::Webview { action } => {
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            match action {
                WebviewCmd::List => {
                    let raw = client.request("webviews")?;
                    let v = mcp::check_daemon_action_ok(&raw, "cli")?;
                    let eps: Vec<cdp::WebViewSocketEndpoint> = serde_json::from_value(
                        v.get("endpoints")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!([])),
                    )
                    .unwrap_or_default();

                    if eps.is_empty() {
                        println!(
                            "[DroidDOM WebView] No live @*devtools_remote* Unix sockets currently open on {}.",
                            client.serial
                        );
                        println!(
                            "(Tip: Standard release WebViews still expose full HTML roles/links via `droiddom snapshot` AXTree Bundle extras!)"
                        );
                        return Ok(());
                    }

                    for ep in eps {
                        println!("Socket: @{} (pid={} pkg={})", ep.socket, ep.pid, ep.pkg);
                        match cdp::list_targets_for_socket(&client.serial, &ep.socket) {
                            Ok(targets) => {
                                for (idx, t) in targets.iter().enumerate() {
                                    println!(
                                        "  [{}] ({}) \"{}\" -> {}",
                                        idx, t.target_type, t.title, t.url
                                    );
                                }
                            }
                            Err(e) => println!("  [!] Failed querying /json/list: {}", e),
                        }
                    }
                }
                WebviewCmd::Dom { socket, page } => {
                    let (target, items) =
                        cdp::extract_interactive_dom(&client.serial, &socket, page)?;
                    println!("# CDP Page: \"{}\" ({})", target.title, target.url);
                    for (i, item) in items.iter().enumerate() {
                        println!(
                            "  [{}] <{}> \"{}\" sel=`{}` href={} rect={:?}",
                            i, item.tag, item.text, item.selector, item.href, item.rect
                        );
                    }
                }
                WebviewCmd::Eval {
                    socket,
                    expression,
                    page,
                } => {
                    prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
                    let val = cdp::evaluate_in_webview(&client.serial, &socket, page, &expression)?;
                    println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                }
            }
        }

        Commands::Fleet { action } => match action {
            FleetCmd::List {
                fix_oem,
                json: as_json,
            } => {
                let rows = mcp::list_enriched_fleet_devices(cli.privilege, fix_oem)?;
                let online_total = rows.iter().filter(|r| r.state == "device").count();
                let failed_count = rows.iter().filter(|r| r.state == "device" && !r.ok).count();
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?
                    );
                } else if rows.is_empty() {
                    println!("No ADB devices found.");
                    return Ok(());
                } else {
                    println!(
                        "| {:<18} | {:<6} | {:<12} | {:<6} | {:<18} | {:<20} | {:<24} | {:<24} | {:<10} | {:>9} | {:<20} |",
                        "Serial",
                        "Link",
                        "State",
                        "Status",
                        "Device",
                        "Android / SDK",
                        "ROM",
                        "Privilege",
                        "Screen",
                        "Warm Ping",
                        "Notes"
                    );
                    println!(
                        "|{:-<20}|{:-<8}|{:-<14}|{:-<8}|{:-<20}|{:-<22}|{:-<26}|{:-<26}|{:-<12}|{:-<11}|{:-<22}|",
                        "", "", "", "", "", "", "", "", "", "", ""
                    );
                    for r in &rows {
                        let status = if r.state != "device" {
                            "WAIT"
                        } else if r.ok {
                            "OK"
                        } else {
                            "FAIL"
                        };
                        println!(
                            "| {:<18} | {:<6} | {:<12} | {:<6} | {:<18} | {:<20} | {:<24} | {:<24} | {:<10} | {:>6.2} ms | {:<20} |",
                            r.serial,
                            r.transport,
                            r.state,
                            status,
                            r.model,
                            r.android_sdk,
                            r.rom,
                            r.privilege,
                            r.screen,
                            r.warm_rtt_ms,
                            r.note
                        );
                    }
                }
                if failed_count > 0 {
                    return Err(format!(
                        "{} of {} online fleet device(s) failed readiness check",
                        failed_count, online_total
                    ));
                }
            }
            FleetCmd::StopAll => {
                if let Some(ref s) = cli.serial {
                    return Err(format!(
                        "`fleet stop-all` applies to all online devices and cannot be used with `-s {}`. Run `droiddom -s {} stop` to stop a single device.",
                        s, s
                    ));
                }
                let outcomes = fleet::stop_all_fleet_detailed()?;
                if outcomes.is_empty() {
                    println!("[DroidDOM Fleet] No online ADB devices found.");
                    return Ok(());
                }
                let mut failures = Vec::new();
                for o in &outcomes {
                    if o.ok {
                        match o.stopped_visual_port {
                            Some(p) => println!(
                                "[DroidDOM Fleet] ✓ Stopped daemon & visual mirror (:{}) on {}",
                                p, o.serial
                            ),
                            None => println!("[DroidDOM Fleet] ✓ Stopped daemon on {}", o.serial),
                        }
                    } else {
                        let msg = o.error.as_deref().unwrap_or("unknown error");
                        eprintln!("[DroidDOM Fleet] ✗ {} failed: {}", o.serial, msg);
                        failures.push(format!("{}: {}", o.serial, msg));
                    }
                }
                if !failures.is_empty() {
                    return Err(format!(
                        "Failed stopping {} of {} device(s): {}",
                        failures.len(),
                        outcomes.len(),
                        failures.join(" | ")
                    ));
                }
            }
            FleetCmd::CompatReport { dir } => {
                let out = fleet::generate_compat_matrix_markdown(&dir)?;
                println!("[DroidDOM Fleet] Generated compatibility matrix -> {}", out);
            }
        },

        Commands::Click {
            target,
            long,
            label,
        } => {
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let ref_id = parse_ref_id(&target)?;
            let state = load_cached_state(&client.serial)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@{} not found in latest snapshot", ref_id))?;

            let badge = label.unwrap_or_else(|| {
                short_el_desc(if long { "Long-click" } else { "Click" }, ref_id, &el.label)
            });
            let t0 = Instant::now();
            let out_str = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                let raw = cdp::click_css_selector_in_target(
                    &client.serial,
                    sock,
                    el.target_id.as_deref(),
                    sel,
                )?;
                check_cdp_response_ok(&raw)?
            } else {
                let op = if long {
                    "long_click_node"
                } else {
                    "click_node"
                };
                let cmd = if state.snapshot_epoch > 0 {
                    format!("{}\t{}\t{}", op, el.raw_id, state.snapshot_epoch)
                } else {
                    format!("{}\t{}", op, el.raw_id)
                };
                let raw = client.request(&cmd)?;
                mcp::check_daemon_action_ok(&raw, "cli")?;
                raw
            };
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": if long { "long_click" } else { "click" },
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out_str);
        }

        Commands::Type {
            target,
            text,
            clear,
            submit,
            label,
        } => {
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let ref_id = parse_ref_id(&target)?;
            let state = load_cached_state(&client.serial)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@{} not found in latest snapshot", ref_id))?;

            let preview: String = text
                .replace(['\t', '\r', '\n'], " ")
                .chars()
                .take(20)
                .collect();
            let badge = label.unwrap_or_else(|| format!("Type \"{}\" -> @{}", preview, ref_id));

            let t0 = Instant::now();
            let out_str = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                if clear && !text.is_empty() {
                    let clr = cdp::fill_css_selector_in_target(
                        &client.serial,
                        sock,
                        el.target_id.as_deref(),
                        sel,
                        "",
                    )?;
                    check_cdp_response_ok(&clr)?;
                }
                let raw = cdp::fill_css_selector_in_target(
                    &client.serial,
                    sock,
                    el.target_id.as_deref(),
                    sel,
                    &text,
                )?;
                check_cdp_response_ok(&raw)?
            } else {
                if clear && !text.is_empty() {
                    let clr_cmd = if state.snapshot_epoch > 0 {
                        format!("set_text\t{}\t\t{}", el.raw_id, state.snapshot_epoch)
                    } else {
                        format!("set_text\t{}\t", el.raw_id)
                    };
                    let clr_raw = client.request(&clr_cmd)?;
                    mcp::check_daemon_action_ok(&clr_raw, "cli")?;
                }
                let b64 = adb_ops::base64_encode(text.as_bytes());
                let cmd = if state.snapshot_epoch > 0 {
                    format!("set_text\t{}\t{}\t{}", el.raw_id, b64, state.snapshot_epoch)
                } else {
                    format!("set_text\t{}\t{}", el.raw_id, b64)
                };
                let raw = client.request(&cmd)?;
                mcp::check_daemon_action_ok(&raw, "cli")?;
                raw
            };

            if submit {
                let sub_raw = client.request("key\t66")?;
                mcp::check_daemon_action_ok(&sub_raw, "cli")?;
            }
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "type",
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out_str);
        }

        Commands::Scroll {
            target,
            direction,
            label,
        } => {
            let dir = mcp::validate_scroll_direction(&direction)?;
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let ref_id = parse_ref_id(&target)?;
            let state = load_cached_state(&client.serial)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@{} not found in latest snapshot", ref_id))?;

            let badge = label.unwrap_or_else(|| format!("Scroll {} @{}", dir, ref_id));
            let t0 = Instant::now();
            let cmd = if state.snapshot_epoch > 0 {
                format!(
                    "scroll_node\t{}\t{}\t{}",
                    el.raw_id, dir, state.snapshot_epoch
                )
            } else {
                format!("scroll_node\t{}\t{}", el.raw_id, dir)
            };
            let out_str = client.request(&cmd)?;
            mcp::check_daemon_action_ok(&out_str, "cli")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "scroll",
                    "ref_id": ref_id,
                    "x": el.center[0],
                    "y": el.center[1],
                    "bounds": el.bounds,
                    "label": badge,
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out_str);
        }

        Commands::Tap { x, y, label } => {
            if !x.is_finite() || !y.is_finite() {
                return Err("Coordinates x and y must be finite numbers".into());
            }
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let t0 = Instant::now();
            let out_str = client.request(&format!("tap\t{}\t{}", x, y))?;
            mcp::check_daemon_action_ok(&out_str, "cli")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "tap",
                    "x": x.round() as i32,
                    "y": y.round() as i32,
                    "label": label.unwrap_or_else(|| format!("Tap ({:.0}, {:.0})", x, y)),
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out_str);
        }

        Commands::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
            label,
        } => {
            if ![x1, y1, x2, y2].iter().all(|v| v.is_finite()) {
                return Err("Swipe coordinates must be finite numbers".into());
            }
            let clamped_ms = (duration_ms as u64).clamp(30, 5000);
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let t0 = Instant::now();
            let cmd = format!("swipe\t{}\t{}\t{}\t{}\t{}", x1, y1, x2, y2, clamped_ms);
            let out_str = client.request_with_timeout(&cmd, clamped_ms.saturating_add(5000))?;
            mcp::check_daemon_action_ok(&out_str, "cli")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "swipe",
                    "x": x2.round() as i32,
                    "y": y2.round() as i32,
                    "label": label.unwrap_or_else(|| format!("Swipe ({:.0},{:.0}) -> ({:.0},{:.0})", x1, y1, x2, y2)),
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out_str);
        }

        Commands::Key { keycode, label } => {
            let code = mcp::parse_android_keycode_str(&keycode)?;
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let t0 = Instant::now();
            let out_str = client.request(&format!("key\t{}", code))?;
            mcp::check_daemon_action_ok(&out_str, "cli")?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let key_name = match code {
                3 => "HOME",
                4 => "BACK",
                66 => "ENTER",
                67 => "DEL",
                111 => "ESC",
                187 => "RECENTS",
                _ => "KEY",
            };
            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "key",
                    "label": label.unwrap_or_else(|| format!("Key {} ({})", key_name, code)),
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out_str);
        }

        Commands::Bench { iterations, force } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            let iterations = iterations.max(1);
            let deck_active = live::query_visual_deck_url(&serial).is_some();
            let ctrl = live::get_live_control_state(&serial);
            if !force && (deck_active || ctrl.mode != "agent") {
                return Err(format!(
                    "Refusing to run `bench` on {} while a Visual Deck (active={}) or human control gate (mode={}) is active, because `bench` stops the resident daemon to measure legacy `uiautomator dump`. Switch to headless / resume first, or pass `droiddom bench --force`.",
                    serial, deck_active, ctrl.mode
                ));
            }

            println!(
                concat!(
                    "=== DroidDOM v",
                    env!("CARGO_PKG_VERSION"),
                    " Live Hardware Benchmark on {} ({} warm runs) ==="
                ),
                serial, iterations
            );

            let mut client = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;
            let _ = client.request("snapshot")?;

            let mut droid_rtts = Vec::new();
            let mut droid_agent_ms = Vec::new();
            let mut droid_tokens = 0usize;
            let mut droid_bytes = 0usize;

            for _ in 0..iterations {
                let t0 = Instant::now();
                let resp = client.request("snapshot")?;
                let rtt = t0.elapsed().as_secs_f64() * 1000.0;
                mcp::check_daemon_action_ok(&resp, "cli")?;
                let snap: RawSnapshot = serde_json::from_str(&resp).map_err(|e| e.to_string())?;
                let compiled = compile_semantic_dom(&serial, &snap, &[], false);
                droid_rtts.push(rtt);
                droid_agent_ms.push(snap.agent_latency_us as f64 / 1000.0);
                droid_tokens = compiled.estimated_tokens;
                droid_bytes = compiled.compact_text.len();
            }

            eprintln!(
                "[DroidDOM Bench] Temporarily stopping resident daemon on {} for legacy uiautomator A/B measurement...",
                serial
            );
            stop_daemon(Some(&serial))?;

            let t_legacy = Instant::now();
            let legacy_xml = adb_ops::run_adb_timeout(
                &[
                    "-s",
                    &serial,
                    "shell",
                    "uiautomator dump --windows /data/local/tmp/bench_dump.xml >/dev/null 2>&1 && cat /data/local/tmp/bench_dump.xml || true",
                ],
                20_000,
            )?;
            let legacy_ms = t_legacy.elapsed().as_secs_f64() * 1000.0;
            let legacy_bytes = legacy_xml.len();
            let legacy_tokens = (legacy_xml.chars().count() as f64 / 3.2).ceil() as usize;

            let _ = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;

            let avg_rtt = droid_rtts.iter().sum::<f64>() / droid_rtts.len() as f64;
            let min_rtt = droid_rtts.iter().cloned().fold(f64::INFINITY, f64::min);
            let avg_agent = droid_agent_ms.iter().sum::<f64>() / droid_agent_ms.len() as f64;
            let speedup = legacy_ms / avg_rtt;
            let token_saving = if legacy_tokens > 0 {
                (1.0 - (droid_tokens as f64 / legacy_tokens as f64)) * 100.0
            } else {
                0.0
            };

            println!();
            let engine_header = concat!("DroidDOM v", env!("CARGO_PKG_VERSION"), " Engine");
            println!(
                "| Metric                     | Legacy `uiautomator dump` | {:<24} | Improvement        |",
                engine_header
            );
            println!(
                "|----------------------------|---------------------------|--------------------------|--------------------|"
            );
            println!(
                "| End-to-End Host Latency    | {:>20.2} ms   | {:>19.2} ms   | {:>14.1}x faster |",
                legacy_ms, avg_rtt, speedup
            );
            println!(
                "| Best Warm Frame Latency    | {:>20.2} ms   | {:>19.2} ms   | On-device {:.2} ms  |",
                legacy_ms, min_rtt, avg_agent
            );
            println!(
                "| Output Payload Size        | {:>20} B    | {:>19} B    | {:>14.1}% smaller|",
                legacy_bytes,
                droid_bytes,
                if legacy_bytes > 0 {
                    (1.0 - droid_bytes as f64 / legacy_bytes as f64) * 100.0
                } else {
                    0.0
                }
            );
            println!(
                "| Estimated LLM Context Cost | {:>17} tokens  | {:>16} tokens  | {:>14.1}% saved  |",
                legacy_tokens, droid_tokens, token_saving
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn test_cli_debug_assert_and_screen_power_rotate_parsing() {
        <Cli as CommandFactory>::command().debug_assert();

        let sp = Cli::try_parse_from(["droiddom", "-s", "7582f0ad", "screen-power", "off"])
            .expect("parse screen-power off");
        assert_eq!(sp.serial.as_deref(), Some("7582f0ad"));
        match sp.command {
            Commands::ScreenPower { state } => assert_eq!(state, "off"),
            _ => panic!("expected Commands::ScreenPower"),
        }

        let sp_with_mode =
            Cli::try_parse_from(["droiddom", "--mode", "headless", "screen-power", "on"])
                .expect("parse screen-power with global --mode");
        assert_eq!(sp_with_mode.mode, UiMode::Headless);
        match sp_with_mode.command {
            Commands::ScreenPower { state } => assert_eq!(state, "on"),
            _ => panic!("expected Commands::ScreenPower"),
        }

        let rot_auto = Cli::try_parse_from(["droiddom", "-s", "7582f0ad", "rotate", "auto"])
            .expect("parse rotate auto");
        assert_eq!(rot_auto.serial.as_deref(), Some("7582f0ad"));
        match rot_auto.command {
            Commands::Rotate { orientation } => assert_eq!(orientation, "auto"),
            _ => panic!("expected Commands::Rotate"),
        }

        let rot_default = Cli::try_parse_from(["droiddom", "rotate"]).expect("parse rotate");
        match rot_default.command {
            Commands::Rotate { orientation } => assert_eq!(orientation, "toggle"),
            _ => panic!("expected Commands::Rotate"),
        }

        let disc_hp = Cli::try_parse_from(["droiddom", "wifi", "disconnect", "192.168.1.50:5555"])
            .expect("parse wifi disconnect host_port");
        match disc_hp.command {
            Commands::Wifi {
                action: WifiCmd::Disconnect { host_port, all },
            } => {
                assert_eq!(host_port.as_deref(), Some("192.168.1.50:5555"));
                assert!(!all);
            }
            _ => panic!("expected WifiCmd::Disconnect"),
        }

        let disc_all = Cli::try_parse_from(["droiddom", "wifi", "disconnect", "--all"])
            .expect("parse wifi disconnect --all");
        match disc_all.command {
            Commands::Wifi {
                action: WifiCmd::Disconnect { host_port, all },
            } => {
                assert!(host_port.is_none());
                assert!(all);
            }
            _ => panic!("expected WifiCmd::Disconnect"),
        }

        assert!(
            Cli::try_parse_from([
                "droiddom",
                "wifi",
                "disconnect",
                "192.168.1.50:5555",
                "--all"
            ])
            .is_err()
        );
    }
}
