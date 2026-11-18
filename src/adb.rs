use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub static EMBEDDED_AGENT_JAR: &[u8] = include_bytes!("../agent/build/droiddom-agent.jar");
const REMOTE_JAR_PATH: &str = "/data/local/tmp/droiddom-agent.jar";
const DEVICE_TCP_TARGET: &str = "tcp:27918";
const DEVICE_VIDEO_TCP_TARGET: &str = "tcp:27919";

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

pub struct DaemonClient {
    pub serial: String,
    pub port: u16,
    pub flavor: RootFlavor,
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct FastPathConnEntry {
    serial: String,
    port: u16,
    flavor: RootFlavor,
    mode_tag: u8,
    jar_len: usize,
}

fn mode_to_tag(mode: PrivilegeMode) -> u8 {
    match mode {
        PrivilegeMode::Auto => 0,
        PrivilegeMode::Root => 1,
        PrivilegeMode::Shell => 2,
    }
}

fn fastpath_cache_file(serial_hint: Option<&str>) -> PathBuf {
    let key = match serial_hint {
        Some(s) if !s.trim().is_empty() => s
            .trim()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>(),
        _ => "default".to_string(),
    };
    env::temp_dir().join(format!("droiddom_fastconn_{}.json", key))
}

fn save_fastpath_entry(
    serial_hint: Option<&str>,
    serial: &str,
    port: u16,
    flavor: RootFlavor,
    mode: PrivilegeMode,
) {
    let entry = FastPathConnEntry {
        serial: serial.to_string(),
        port,
        flavor,
        mode_tag: mode_to_tag(mode),
        jar_len: EMBEDDED_AGENT_JAR.len(),
    };
    if let Ok(json_str) = serde_json::to_string(&entry) {
        let _ = fs::write(fastpath_cache_file(Some(serial)), &json_str);
        if serial_hint.is_none() {
            let _ = fs::write(fastpath_cache_file(None), &json_str);
        }
    }
}

impl DaemonClient {
    pub fn connect_or_spawn(serial_opt: Option<&str>, mode: PrivilegeMode) -> Result<Self, String> {
        // 0. Ultra-fast zero-ADB-spawn warm TCP path (<0.3ms connect, skips spawning 4 `adb.exe` processes!)
        if let Ok(raw) = fs::read_to_string(fastpath_cache_file(serial_opt))
            && let Ok(cached) = serde_json::from_str::<FastPathConnEntry>(&raw)
            && cached.jar_len == EMBEDDED_AGENT_JAR.len()
            && cached.mode_tag == mode_to_tag(mode)
            && serial_opt.is_none_or(|s| s.trim().is_empty() || s.trim() == cached.serial)
            && let Ok(stream) = TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], cached.port)),
                Duration::from_millis(90),
            )
        {
            stream.set_nodelay(true).ok();
            stream
                .set_read_timeout(Some(Duration::from_millis(8000)))
                .ok();
            if let Ok(reader_stream) = stream.try_clone() {
                let mut client = Self {
                    serial: cached.serial,
                    port: cached.port,
                    flavor: cached.flavor,
                    stream,
                    reader: BufReader::new(reader_stream),
                };
                if client.ping().is_ok() {
                    return Ok(client);
                }
            }
        }

        let serial = resolve_serial(serial_opt)?;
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

        // 1. Reuse warm daemon if already alive AND matches our embedded agent jar byte-length
        if remote_jar_matches_embedded(&serial)
            && let Some(existing_port) = find_existing_forward_port(&serial)
            && let Ok(mut client) = Self::try_dial(&serial, existing_port, target_flavor)
            && client.ping().is_ok()
        {
            save_fastpath_entry(serial_opt, &serial, existing_port, target_flavor, mode);
            return Ok(client);
        }

        // 2. Push embedded jar (content-addressed local temp file for safe parallel multi-phone boot)
        push_embedded_jar(&serial)?;

        // 3. Spawn detached resident daemon using resolved RootFlavor
        spawn_remote_daemon(&serial, target_flavor)?;

        // 4. Forward dynamic host TCP port -> localabstract:droiddom
        let port = setup_adb_forward(&serial)?;

        // 5. Poll socket readiness up to 3.5s
        let deadline = Instant::now() + Duration::from_millis(3500);
        let mut last_err = String::from("Daemon socket not ready");
        while Instant::now() < deadline {
            match Self::try_dial(&serial, port, target_flavor) {
                Ok(mut client) => match client.ping() {
                    Ok(()) => {
                        save_fastpath_entry(serial_opt, &serial, port, target_flavor, mode);
                        return Ok(client);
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
        let stream = TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", port).parse().unwrap(),
            Duration::from_millis(400),
        )
        .map_err(|e| e.to_string())?;
        stream.set_nodelay(true).ok();
        stream
            .set_read_timeout(Some(Duration::from_millis(8000)))
            .ok();
        let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        Ok(Self {
            serial: serial.to_string(),
            port,
            flavor,
            stream,
            reader: BufReader::new(reader_stream),
        })
    }

    pub fn request(&mut self, cmd_line: &str) -> Result<String, String> {
        self.stream
            .write_all(format!("{}\n", cmd_line).as_bytes())
            .map_err(|e| format!("Socket write error: {}", e))?;
        self.stream
            .flush()
            .map_err(|e| format!("Socket flush error: {}", e))?;

        let mut resp = String::new();
        let n = self
            .reader
            .read_line(&mut resp)
            .map_err(|e| format!("Socket read error: {}", e))?;
        if n == 0 {
            return Err("Daemon closed connection".into());
        }
        Ok(resp.trim().to_string())
    }

    pub fn ping(&mut self) -> Result<(), String> {
        let r = self.request("ping")?;
        if r.contains("\"pong\":true") {
            Ok(())
        } else {
            Err(format!("Unexpected ping response: {}", r))
        }
    }
}

pub fn list_online_serials() -> Result<Vec<String>, String> {
    let out = Command::new("adb")
        .arg("devices")
        .output()
        .map_err(|e| format!("Failed to invoke `adb`: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut devices = Vec::new();
    for line in stdout.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[1] == "device" {
            devices.push(parts[0].to_string());
        }
    }
    Ok(devices)
}

pub fn resolve_serial(serial_opt: Option<&str>) -> Result<String, String> {
    if let Some(s) = serial_opt
        && !s.trim().is_empty()
    {
        return Ok(s.trim().to_string());
    }
    let devices = list_online_serials()?;
    devices
        .into_iter()
        .next()
        .ok_or_else(|| "No online ADB devices found (`adb devices`).".into())
}

pub fn probe_root_flavor(serial: &str) -> RootFlavor {
    if let Ok(out) = Command::new("adb")
        .args(["-s", serial, "shell", "id"])
        .output()
        && String::from_utf8_lossy(&out.stdout).contains("uid=0")
    {
        return RootFlavor::DirectAdbRoot;
    }
    if let Ok(out) = Command::new("adb")
        .args(["-s", serial, "shell", "su -c id"])
        .output()
        && String::from_utf8_lossy(&out.stdout).contains("uid=0")
    {
        return RootFlavor::SuDashC;
    }
    if let Ok(out) = Command::new("adb")
        .args(["-s", serial, "shell", "su 0 sh -c id"])
        .output()
        && String::from_utf8_lossy(&out.stdout).contains("uid=0")
    {
        return RootFlavor::SuZeroSh;
    }
    RootFlavor::UnrootedShell
}

fn remote_jar_matches_embedded(serial: &str) -> bool {
    let Ok(out) = Command::new("adb")
        .args([
            "-s",
            serial,
            "shell",
            &format!("stat -c %s {} 2>/dev/null", REMOTE_JAR_PATH),
        ])
        .output()
    else {
        return false;
    };
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    s.parse::<usize>().ok() == Some(EMBEDDED_AGENT_JAR.len())
}

pub fn find_existing_forward_port(serial: &str) -> Option<u16> {
    find_forward_for_target(serial, DEVICE_TCP_TARGET)
}

fn find_forward_for_target(serial: &str, remote_target: &str) -> Option<u16> {
    let out = Command::new("adb")
        .args(["-s", serial, "forward", "--list"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3
            && parts[0] == serial
            && parts[2] == remote_target
            && let Some(port_str) = parts[1].strip_prefix("tcp:")
            && let Ok(p) = port_str.parse::<u16>()
        {
            return Some(p);
        }
    }
    None
}

fn setup_adb_forward_target(serial: &str, remote_target: &str) -> Result<u16, String> {
    let out = Command::new("adb")
        .args(["-s", serial, "forward", "tcp:0", remote_target])
        .output()
        .map_err(|e| format!("adb forward failed: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "adb forward error: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let port_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    port_str
        .parse::<u16>()
        .map_err(|e| format!("Failed to parse forwarded port '{}': {}", port_str, e))
}

fn setup_adb_forward(serial: &str) -> Result<u16, String> {
    setup_adb_forward_target(serial, DEVICE_TCP_TARGET)
}

pub fn ensure_video_forward_port(serial: &str) -> Result<u16, String> {
    if let Some(existing) = find_forward_for_target(serial, DEVICE_VIDEO_TCP_TARGET) {
        return Ok(existing);
    }
    setup_adb_forward_target(serial, DEVICE_VIDEO_TCP_TARGET)
}

fn push_embedded_jar(serial: &str) -> Result<(), String> {
    let safe_serial: String = serial
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let tmp_path: PathBuf = env::temp_dir().join(format!(
        "droiddom-agent-{}-{}.jar",
        EMBEDDED_AGENT_JAR.len(),
        safe_serial
    ));
    fs::write(&tmp_path, EMBEDDED_AGENT_JAR)
        .map_err(|e| format!("Failed writing temp agent jar: {}", e))?;

    let out = Command::new("adb")
        .args([
            "-s",
            serial,
            "push",
            tmp_path.to_str().unwrap(),
            REMOTE_JAR_PATH,
        ])
        .output()
        .map_err(|e| format!("adb push failed: {}", e))?;

    let _ = fs::remove_file(&tmp_path);

    if !out.status.success() {
        return Err(format!(
            "adb push failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn spawn_remote_daemon(serial: &str, flavor: RootFlavor) -> Result<(), String> {
    // Always use highest available privilege to clean up any prior daemon (e.g. switching root -> shell)
    let cleanup_flavor = probe_root_flavor(serial);
    let kill_inner = "pkill -f dev.droiddom.agent.Main >/dev/null 2>&1 || true";
    let _ = Command::new("adb")
        .args([
            "-s",
            serial,
            "shell",
            &cleanup_flavor.wrap_shell_cmd(kill_inner),
        ])
        .output();

    let inner_start = if flavor.is_root() {
        format!(
            "CLASSPATH={} nohup app_process / dev.droiddom.agent.Main >/data/local/tmp/droiddom-root.log 2>&1 </dev/null &",
            REMOTE_JAR_PATH
        )
    } else {
        format!(
            "ANDROID_DATA=/data/local/tmp CLASSPATH={} nohup app_process / dev.droiddom.agent.Main >/data/local/tmp/droiddom-shell.log 2>&1 </dev/null &",
            REMOTE_JAR_PATH
        )
    };

    let wrapped = flavor.wrap_shell_cmd(&inner_start);
    let mut child = Command::new("adb")
        .args(["-s", serial, "shell", &wrapped])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed spawning remote daemon: {}", e))?;

    thread::sleep(Duration::from_millis(120));
    let _ = child.try_wait();
    Ok(())
}

/// Applies safe, reversible Android 14-17 test-fleet tuning on rooted devices:
/// - Disables Android 12-17 PhantomProcessKiller throttling for multi-agent sessions
/// - Enables Xiaomi HyperOS `persist.security.adbinput=1` if running on Xiaomi/Redmi
pub fn apply_oem_fleet_tuning(serial: &str, flavor: RootFlavor) -> Result<Vec<String>, String> {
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
        let out = Command::new("adb")
            .args(["-s", serial, "shell", &flavor.wrap_shell_cmd(inner)])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            applied.push(desc.to_string());
        }
    }
    Ok(applied)
}

pub fn stop_daemon(serial_opt: Option<&str>) -> Result<String, String> {
    let serial = resolve_serial(serial_opt)?;
    let flavor = probe_root_flavor(&serial);
    if let Some(port) = find_existing_forward_port(&serial) {
        if let Ok(mut client) = DaemonClient::try_dial(&serial, port, flavor) {
            let _ = client.request("quit");
        }
        let _ = Command::new("adb")
            .args([
                "-s",
                &serial,
                "forward",
                "--remove",
                &format!("tcp:{}", port),
            ])
            .output();
    }
    if let Some(vport) = find_forward_for_target(&serial, DEVICE_VIDEO_TCP_TARGET) {
        let _ = Command::new("adb")
            .args([
                "-s",
                &serial,
                "forward",
                "--remove",
                &format!("tcp:{}", vport),
            ])
            .output();
    }
    let kill_cmd =
        flavor.wrap_shell_cmd("pkill -f dev.droiddom.agent.Main >/dev/null 2>&1 || true");
    let _ = Command::new("adb")
        .args(["-s", &serial, "shell", &kill_cmd])
        .output();
    let _ = fs::remove_file(fastpath_cache_file(Some(&serial)));
    let _ = fs::remove_file(fastpath_cache_file(None));
    Ok(serial)
}

pub fn state_cache_path(serial: &str) -> PathBuf {
    let safe: String = serial
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    env::temp_dir().join(format!("droiddom_refs_{}.json", safe))
}
