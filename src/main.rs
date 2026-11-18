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
    DaemonClient, PrivilegeMode, apply_oem_fleet_tuning, probe_root_flavor, resolve_serial,
    state_cache_path, stop_daemon,
};
use clap::{Parser, Subcommand};
use compiler::{
    CdpAttachment, PersistedSessionState, RawSnapshot, compile_semantic_dom, compute_diff,
};
use live::UiMode;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "droiddom",
    version = "0.3.0",
    about = "Sub-10ms Android semantic DOM bridge, transparent 60fps H.264 desktop overlay, and MCP server (API 29-37)"
)]
struct Cli {
    /// Target ADB device serial (auto-selects first online device if omitted)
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
    #[arg(long, global = true)]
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
        /// Local HTTP/WebSocket port for the overlay server
        #[arg(long, default_value_t = live::DEFAULT_LIVE_UI_PORT)]
        port: u16,

        /// Do not auto-open the standalone overlay window
        #[arg(long)]
        no_open: bool,

        /// Do not auto-wake sleeping display on startup
        #[arg(long)]
        no_wake: bool,
    },

    /// Print the embedded SKILL.md guide for coding agents
    Skill,

    /// Configure DroidDOM (SKILL.md + MCP) for installed coding agents
    Connect {
        /// Target agent (`status`, `snippet`, `claude-code`, `codex`, `cursor`, `windsurf`, `claude-desktop`, `all`)
        #[arg(default_value = "status")]
        target: String,

        /// Preview changes without modifying config files
        #[arg(long)]
        dry_run: bool,
    },

    /// Launch an Android package, URL, Settings alias (`settings`, `wifi`, `display`, `about`), or app keyword
    Open {
        /// URL (`https://...`), Settings alias, package name (`com.android.chrome`), or app keyword
        target: String,

        /// Pointer intent label shown in visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Pause agent execution and hand control to the human operator
    Handoff {
        /// Message displayed in the bottom control bar (e.g. CAPTCHA / 2FA / Payment)
        #[arg(default_value = "Manual verification needed - click Resume when done")]
        reason: String,

        /// Optional overlay port override
        #[arg(long)]
        port: Option<u16>,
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

    /// Inspect Android 16/17 framework capabilities, ROM security flags, multi-display IDs, and optionally apply fleet tuning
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

        /// Output raw JSON from on-device agent
        #[arg(long)]
        raw_json: bool,
    },

    /// Inspect and interact directly with live WebView / Chromium / XWeb CDP sockets
    Webview {
        #[command(subcommand)]
        action: WebviewCmd,
    },

    /// Parallel multi-device Android 14-17 fleet orchestration & compatibility matrix tools
    Fleet {
        #[command(subcommand)]
        action: FleetCmd,
    },

    /// Wake up sleeping display and dismiss swipe keyguard (if no PIN is set)
    Wake,

    /// Click an @ref element (Native Binder performAction, Flutter virtual node, or CDP CSS selector)
    Click {
        target: String,
        #[arg(long)]
        long: bool,
        /// Intent badge shown next to the AI comet pointer in Visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Inject instant UTF-8 text into any @ref input (Native, Compose, Flutter, or React/Vue WebView)
    Type {
        target: String,
        text: String,
        /// Intent badge shown next to the AI comet pointer in Visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Scroll a scrollable @ref container (`forward` or `backward`)
    Scroll {
        target: String,
        #[arg(default_value = "forward")]
        direction: String,
        /// Intent badge shown next to the AI comet pointer in Visual mode
        #[arg(long)]
        label: Option<String>,
    },

    /// Tap screen coordinates directly
    Tap {
        x: f32,
        y: f32,
        #[arg(long)]
        label: Option<String>,
    },

    /// Perform smooth ease-out swipe gesture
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

    /// Send Android KeyEvent keycode (4=BACK, 3=HOME, 66=ENTER, 187=RECENTS)
    Key {
        keycode: i32,
        #[arg(long)]
        label: Option<String>,
    },

    /// Run live hardware A/B benchmark: DroidDOM Resident Daemon vs legacy `adb shell uiautomator dump`
    Bench {
        #[arg(short, long, default_value_t = 5)]
        iterations: usize,
    },

    /// Stop the resident on-device daemon, close any background Visual Mirror, and clean up ADB forwards
    Stop,

    /// Capture instant in-memory SurfaceFlinger screenshot (~40ms, for Canvas games, CAPTCHAs, maps, QR codes, or non-DOM views)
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
    Mcp,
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
    /// Clear application data and cache (`pm clear`)
    Clear { pkg: String },
    /// Install an APK (`adb install -r -g` with auto-granted runtime permissions)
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
    /// Pair Android 11+ Wireless Debugging (`ip:port` + 6-digit pairing code)
    Pair { host_port: String, code: String },
    /// Connect to wireless ADB endpoint (`ip:port`)
    Connect { host_port: String },
    /// Disconnect wireless ADB endpoint
    Disconnect { host_port: Option<String> },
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

    /// Visual Agent Mode: spawns detached 60fps Neural Live Mirror so every subsequent CLI/MCP call animates live
    Visual {
        #[arg(long, default_value_t = live::DEFAULT_LIVE_UI_PORT)]
        port: u16,

        /// Start the background visual server without popping open a browser window
        #[arg(long)]
        no_open: bool,
    },

    /// Show current session mode (`HEADLESS` vs `VISUAL`) and connected device status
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
    },
    StopAll,
    CompatReport {
        #[arg(long, default_value = "compat-matrix")]
        dir: PathBuf,
    },
}

fn resolve_ui_mode(cli: &Cli) -> UiMode {
    if cli.visual {
        UiMode::Visual
    } else if cli.headless {
        UiMode::Headless
    } else {
        cli.mode
    }
}

fn prepare_ui_gate(
    serial: &str,
    privilege: PrivilegeMode,
    ui_mode: UiMode,
    check_gate: bool,
) -> Result<(), String> {
    match ui_mode {
        UiMode::Headless => {
            if check_gate {
                live::enforce_live_control_gate(serial)?;
            }
            Ok(())
        }
        UiMode::Visual => {
            let _ = live::ensure_background_visual_deck(
                Some(serial),
                privilege,
                live::DEFAULT_LIVE_UI_PORT,
                true,
            )?;
            if check_gate {
                live::enforce_live_control_gate(serial)?;
            }
            Ok(())
        }
        UiMode::Auto => {
            if check_gate {
                live::enforce_live_control_gate(serial)?;
            }
            Ok(())
        }
    }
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
    let p = state_cache_path(serial);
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

fn main() {
    if let Err(err) = run() {
        eprintln!("[DroidDOM Error] {}", err);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let ui_mode = resolve_ui_mode(&cli);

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
                let active_port = live::ensure_background_visual_deck(
                    Some(&serial),
                    cli.privilege,
                    port,
                    !no_open,
                )?;
                println!(
                    "[DroidDOM Mode] Switched {} -> VISUAL (60fps Neural Live Mirror active at http://127.0.0.1:{})",
                    serial, active_port
                );
            }
            ModeCmd::Status => {
                let serial = resolve_serial(cli.serial.as_deref())?;
                let mut client = DaemonClient::connect_or_spawn(Some(&serial), cli.privilege)?;
                let t0 = Instant::now();
                client.ping()?;
                let ping_ms = t0.elapsed().as_secs_f64() * 1000.0;
                match live::query_visual_deck_url(&serial) {
                    Some(url) => println!(
                        "[DroidDOM Status] Device={} | Mode=VISUAL | Mirror={} | WarmPing={:.2}ms",
                        serial, url, ping_ms
                    ),
                    None => println!(
                        "[DroidDOM Status] Device={} | Mode=HEADLESS (Zero-UI) | WarmPing={:.2}ms",
                        serial, ping_ms
                    ),
                }
            }
        },

        Commands::Live {
            port,
            no_open,
            no_wake,
        } => {
            live::run_live_server(
                cli.serial.as_deref(),
                cli.privilege,
                port,
                !no_open,
                !no_wake,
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
                let results = connect::connect_agent(agent, use_visual, dry_run)?;
                for line in results {
                    println!("[DroidDOM Connect] ✓ {}", line);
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

        Commands::Handoff { reason, port } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            if ui_mode == UiMode::Visual {
                let _ = live::ensure_background_visual_deck(
                    Some(&serial),
                    cli.privilege,
                    port.unwrap_or(live::DEFAULT_LIVE_UI_PORT),
                    true,
                );
            }
            let resp = live::set_live_control_state(Some(&serial), port, "handoff", &reason)?;
            println!(
                "[DroidDOM Handoff] Waiting for human operator: {} | {}",
                reason, resp
            );
        }

        Commands::Resume { reason, port } => {
            let resp = live::set_live_control_state(cli.serial.as_deref(), port, "agent", &reason)?;
            println!("[DroidDOM Resume] AI Agent control restored: {}", resp);
        }

        Commands::Stop => {
            let _ = live::stop_background_visual_deck(cli.serial.as_deref());
            let s = stop_daemon(cli.serial.as_deref())?;
            println!(
                "[DroidDOM] Stopped resident daemon and visual mirror on {}",
                s
            );
        }

        Commands::Mcp => {
            mcp::run_mcp_stdio_server(cli.serial, cli.privilege, ui_mode)?;
        }

        Commands::Screenshot {
            output,
            max_width,
            quality,
            png,
        } => {
            let shot = adb_ops::capture_screenshot(
                cli.serial.as_deref(),
                cli.privilege,
                output.as_deref(),
                max_width,
                quality,
                png,
            )?;
            println!(
                "[DroidDOM Screenshot] Saved {} ({}x{} from {}x{}, {:.1} ms)",
                shot.path.display(),
                shot.width,
                shot.height,
                shot.orig_width,
                shot.orig_height,
                shot.elapsed_ms
            );
        }

        Commands::Clipboard { action } => match action {
            ClipboardCmd::Get => {
                println!(
                    "{}",
                    adb_ops::clipboard_get(cli.serial.as_deref(), cli.privilege)?
                );
            }
            ClipboardCmd::Set { text } => {
                println!(
                    "{}",
                    adb_ops::clipboard_set(cli.serial.as_deref(), cli.privilege, &text)?
                );
            }
        },

        Commands::App { action } => match action {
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
                    adb_ops::app_list(cli.serial.as_deref(), scope, filter.as_deref())?
                );
            }
            AppCmd::Current => println!("{}", adb_ops::app_current(cli.serial.as_deref())?),
            AppCmd::Info { pkg } => println!("{}", adb_ops::app_info(cli.serial.as_deref(), &pkg)?),
            AppCmd::Stop { pkg } => println!("{}", adb_ops::app_stop(cli.serial.as_deref(), &pkg)?),
            AppCmd::Clear { pkg } => {
                println!("{}", adb_ops::app_clear(cli.serial.as_deref(), &pkg)?)
            }
            AppCmd::Install { apk_path } => {
                println!(
                    "{}",
                    adb_ops::app_install(cli.serial.as_deref(), &apk_path)?
                )
            }
            AppCmd::Uninstall { pkg, keep_data } => {
                println!(
                    "{}",
                    adb_ops::app_uninstall(cli.serial.as_deref(), &pkg, keep_data)?
                )
            }
        },

        Commands::File { action } => match action {
            FileCmd::Push { local, remote } => {
                println!(
                    "{}",
                    adb_ops::file_push(cli.serial.as_deref(), &local, remote.as_deref())?
                );
            }
            FileCmd::Pull { remote, local } => {
                println!(
                    "{}",
                    adb_ops::file_pull(cli.serial.as_deref(), &remote, local.as_deref())?
                );
            }
            FileCmd::Ls { remote_dir } => {
                println!("{}", adb_ops::file_ls(cli.serial.as_deref(), &remote_dir)?);
            }
            FileCmd::Rm { remote_path } => {
                println!("{}", adb_ops::file_rm(cli.serial.as_deref(), &remote_path)?);
            }
        },

        Commands::Wifi { action } => match action {
            WifiCmd::Enable { port } => {
                println!(
                    "{}",
                    adb_ops::wifi_enable_and_connect(cli.serial.as_deref(), port)?
                );
            }
            WifiCmd::Pair { host_port, code } => {
                println!("{}", adb_ops::wifi_pair(&host_port, &code)?);
            }
            WifiCmd::Connect { host_port } => {
                println!("{}", adb_ops::wifi_connect(&host_port)?);
            }
            WifiCmd::Disconnect { host_port } => {
                println!("{}", adb_ops::wifi_disconnect(host_port.as_deref())?);
            }
            WifiCmd::Ip => {
                let serial = resolve_serial(cli.serial.as_deref())?;
                println!("{}", adb_ops::get_device_wifi_ip(&serial)?);
            }
        },

        Commands::Sys { action } => match action {
            SysCmd::Notifications => {
                println!(
                    "{}",
                    adb_ops::sys_statusbar(cli.serial.as_deref(), "notifications")?
                );
            }
            SysCmd::QuickSettings => {
                println!(
                    "{}",
                    adb_ops::sys_statusbar(cli.serial.as_deref(), "quick-settings")?
                );
            }
            SysCmd::Collapse => {
                println!(
                    "{}",
                    adb_ops::sys_statusbar(cli.serial.as_deref(), "collapse")?
                );
            }
            SysCmd::Logcat { lines, crash, pkg } => {
                println!(
                    "{}",
                    adb_ops::sys_logcat(cli.serial.as_deref(), lines, crash, pkg.as_deref())?
                );
            }
            SysCmd::Prop { key } => {
                println!(
                    "{}",
                    adb_ops::sys_prop(cli.serial.as_deref(), key.as_deref())?
                );
            }
            SysCmd::Shell { command } => {
                let serial = resolve_serial(cli.serial.as_deref())?;
                prepare_ui_gate(&serial, cli.privilege, ui_mode, true)?;
                println!("{}", adb_ops::sys_shell(Some(&serial), &command)?);
            }
        },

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
            let connect_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let t_warm = Instant::now();
            client.ping()?;
            let warm_ping_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
            let active_mode = if live::query_visual_deck_url(&serial).is_some() {
                "VISUAL (60fps Neural Mirror Active)"
            } else {
                "HEADLESS (Zero-UI Sub-10ms Bridge)"
            };

            println!("=== DroidDOM v0.3 Android 16/17 & Multi-ROM Doctor ===");
            println!("Device Serial   : {}", serial);
            println!("Session Mode    : {}", active_mode);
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

        Commands::Wake => {
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            println!("{}", client.request("wake")?);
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
            let wake_val = if wake { 1 } else { 0 };
            let cmd = format!("snapshot\t{}\t{}", disp_val, wake_val);
            let resp = client.request(&cmd)?;
            let host_rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

            if raw_json {
                println!("{}", resp);
                return Ok(());
            }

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
                    "label": format!("Captured {} semantic @refs ({})", refs_count, compiled.state.active_pkg)
                }),
            );

            let cache_path = state_cache_path(&client.serial);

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
                fs::write(
                    &cache_path,
                    serde_json::to_string(&compiled.state).unwrap_or_default(),
                )
                .ok();
                return Ok(());
            }

            fs::write(
                &cache_path,
                serde_json::to_string(&compiled.state).unwrap_or_default(),
            )
            .ok();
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
                    let v: serde_json::Value =
                        serde_json::from_str(&raw).map_err(|e| e.to_string())?;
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
                    let val = cdp::evaluate_in_webview(&client.serial, &socket, page, &expression)?;
                    println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                }
            }
        }

        Commands::Fleet { action } => match action {
            FleetCmd::List { fix_oem } => {
                let rows = fleet::inspect_fleet_parallel(cli.privilege, fix_oem)?;
                if rows.is_empty() {
                    println!("No online ADB devices found.");
                    return Ok(());
                }
                println!(
                    "| {:<18} | {:<18} | {:<20} | {:<28} | {:<28} | {:<10} | {:>9} | {:<18} |",
                    "Serial",
                    "Device",
                    "Android / SDK",
                    "ROM",
                    "Privilege",
                    "Screen",
                    "Warm Ping",
                    "Notes"
                );
                println!(
                    "|{:-<20}|{:-<20}|{:-<22}|{:-<30}|{:-<30}|{:-<12}|{:-<11}|{:-<20}|",
                    "", "", "", "", "", "", "", ""
                );
                for r in rows {
                    println!(
                        "| {:<18} | {:<18} | {:<20} | {:<28} | {:<28} | {:<10} | {:>6.2} ms | {:<18} |",
                        r.serial,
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
            FleetCmd::StopAll => {
                let stopped = fleet::stop_all_fleet()?;
                println!(
                    "[DroidDOM Fleet] Stopped daemons on {} devices: {:?}",
                    stopped.len(),
                    stopped
                );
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
                cdp::click_css_selector(&client.serial, sock, 0, sel)?.to_string()
            } else {
                let op = if long {
                    "long_click_node"
                } else {
                    "click_node"
                };
                client.request(&format!("{}\t{}", op, el.raw_id))?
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

            let clean = text.replace(['\t', '\r', '\n'], " ");
            let preview: String = clean.chars().take(20).collect();
            let badge = label.unwrap_or_else(|| format!("Type \"{}\" -> @{}", preview, ref_id));

            let t0 = Instant::now();
            let out_str = if let (Some(sock), Some(sel)) = (&el.cdp_socket, &el.cdp_selector) {
                cdp::fill_css_selector(&client.serial, sock, 0, sel, &clean)?.to_string()
            } else {
                client.request(&format!("set_text\t{}\t{}", el.raw_id, clean))?
            };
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
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let ref_id = parse_ref_id(&target)?;
            let state = load_cached_state(&client.serial)?;
            let el = state
                .elements
                .get(&ref_id)
                .ok_or_else(|| format!("@{} not found in latest snapshot", ref_id))?;

            let badge = label.unwrap_or_else(|| format!("Scroll {} @{}", direction, ref_id));
            let t0 = Instant::now();
            let out_str = client.request(&format!("scroll_node\t{}\t{}", el.raw_id, direction))?;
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
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let t0 = Instant::now();
            let out_str = client.request(&format!("tap\t{}\t{}", x, y))?;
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
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let t0 = Instant::now();
            let out_str = client.request(&format!(
                "swipe\t{}\t{}\t{}\t{}\t{}",
                x1, y1, x2, y2, duration_ms
            ))?;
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
            let mut client = DaemonClient::connect_or_spawn(cli.serial.as_deref(), cli.privilege)?;
            prepare_ui_gate(&client.serial, cli.privilege, ui_mode, true)?;
            let t0 = Instant::now();
            let out_str = client.request(&format!("key\t{}", keycode))?;
            let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let key_name = match keycode {
                3 => "HOME",
                4 => "BACK",
                66 => "ENTER",
                187 => "RECENTS",
                _ => "KEY",
            };
            dispatch_telemetry(
                &client.serial,
                ui_mode,
                json!({
                    "op": "key",
                    "label": label.unwrap_or_else(|| format!("Key {} ({})", key_name, keycode)),
                    "latency_ms": rtt_ms
                }),
            );
            println!("{}", out_str);
        }

        Commands::Bench { iterations } => {
            let serial = resolve_serial(cli.serial.as_deref())?;
            println!(
                "=== DroidDOM v0.3 Live Hardware Benchmark on {} ({} warm runs) ===",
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
                let snap: RawSnapshot = serde_json::from_str(&resp).map_err(|e| e.to_string())?;
                let compiled = compile_semantic_dom(&serial, &snap, &[], false);
                droid_rtts.push(rtt);
                droid_agent_ms.push(snap.agent_latency_us as f64 / 1000.0);
                droid_tokens = compiled.estimated_tokens;
                droid_bytes = compiled.compact_text.len();
            }

            stop_daemon(Some(&serial))?;

            let t_legacy = Instant::now();
            let dump_out = Command::new("adb")
                .args([
                    "-s",
                    &serial,
                    "shell",
                    "uiautomator dump --windows /data/local/tmp/bench_dump.xml >/dev/null 2>&1 && cat /data/local/tmp/bench_dump.xml || true",
                ])
                .output()
                .map_err(|e| e.to_string())?;
            let legacy_ms = t_legacy.elapsed().as_secs_f64() * 1000.0;
            let legacy_xml = String::from_utf8_lossy(&dump_out.stdout);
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
            println!(
                "| Metric                     | Legacy `uiautomator dump` | DroidDOM v0.3 Engine     | Improvement        |"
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
