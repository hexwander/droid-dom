use crate::adb::{
    AdbDeviceInfo, DaemonClient, PrivilegeMode, apply_oem_fleet_tuning, check_agent_ok,
    list_adb_devices_detailed, probe_root_flavor, resolve_hw_serial_cached_or_probe, stop_daemon,
    validate_serial,
};
use crate::live;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::thread;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetDeviceRow {
    pub serial: String,
    pub ok: bool,
    pub model: String,
    pub android_sdk: String,
    pub rom: String,
    pub privilege: String,
    pub screen: String,
    pub warm_rtt_ms: f64,
    pub webview_sockets: usize,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetStopOutcome {
    pub serial: String,
    pub ok: bool,
    pub stopped_visual_port: Option<u16>,
    pub visual_status: String,
    pub display_restored: Option<bool>,
    pub daemon_stopped: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FleetTargetGroup {
    pub primary_serial: String,
    pub primary_is_usb: bool,
    pub hw_serial: String,
    pub alternate_serials: Vec<String>,
}

fn is_usb_device_entry(dev: &AdbDeviceInfo) -> bool {
    if !dev.transport.trim().is_empty() {
        return dev.transport.trim().eq_ignore_ascii_case("usb");
    }
    let s = dev.serial.trim();
    !s.contains(':') && !s.contains("._tcp")
}

/// Deduplicates online ADB devices by verified `hw_serial`, preferring USB transport over Wi-Fi
/// so dual-transport phones never race parallel `connect_or_spawn` / `stop_daemon` workers (`X-BUG-P1-14`).
pub(crate) fn dedup_online_device_groups(devices: &[AdbDeviceInfo]) -> Vec<FleetTargetGroup> {
    let mut groups: Vec<FleetTargetGroup> = Vec::new();
    let mut by_hw: HashMap<String, usize> = HashMap::new();
    let mut seen_serials: HashSet<String> = HashSet::new();

    for dev in devices {
        if dev.state != "device" || validate_serial(&dev.serial).is_err() {
            continue;
        }
        if !seen_serials.insert(dev.serial.clone()) {
            continue;
        }
        let is_usb = is_usb_device_entry(dev);
        let hw = dev.hw_serial.trim();
        let has_verified_hw = !hw.is_empty() && hw != "-";

        if has_verified_hw && let Some(&idx) = by_hw.get(hw) {
            let grp = &mut groups[idx];
            if is_usb && !grp.primary_is_usb {
                let prev_primary = std::mem::replace(&mut grp.primary_serial, dev.serial.clone());
                grp.primary_is_usb = true;
                grp.alternate_serials.insert(0, prev_primary);
            } else {
                grp.alternate_serials.push(dev.serial.clone());
            }
            continue;
        }

        let idx = groups.len();
        if has_verified_hw {
            by_hw.insert(hw.to_string(), idx);
        }
        groups.push(FleetTargetGroup {
            primary_serial: dev.serial.clone(),
            primary_is_usb: is_usb,
            hw_serial: if has_verified_hw {
                hw.to_string()
            } else {
                String::new()
            },
            alternate_serials: Vec::new(),
        });
    }

    groups
}

fn resolve_deduped_online_groups() -> Result<Vec<FleetTargetGroup>, String> {
    let mut devices = list_adb_devices_detailed(true)?;
    for dev in &mut devices {
        if dev.state == "device"
            && (dev.hw_serial.trim().is_empty() || dev.hw_serial.trim() == "-")
            && let Some(hw) = resolve_hw_serial_cached_or_probe(&dev.serial)
        {
            dev.hw_serial = hw;
        }
    }
    Ok(dedup_online_device_groups(&devices))
}

/// Attempts a direct daemon command-channel physical display wake/restore (`screen_power\ton` + `wake`).
pub fn try_direct_display_restore(serial: &str, privilege: PrivilegeMode) -> Result<(), String> {
    let mut client = DaemonClient::connect_or_spawn(Some(serial), privilege)?;
    let pwr_raw = client.request("screen_power\ton")?;
    check_agent_ok(&pwr_raw)?;
    let _ = client.request("wake");
    Ok(())
}

pub fn inspect_fleet_parallel(
    mode: PrivilegeMode,
    fix_oem: bool,
) -> Result<Vec<FleetDeviceRow>, String> {
    let groups = resolve_deduped_online_groups()?;
    if groups.is_empty() {
        return Ok(Vec::new());
    }

    let rows: Vec<FleetDeviceRow> = thread::scope(|s| {
        let handles: Vec<_> = groups
            .iter()
            .map(|group| {
                let serial_copy = group.primary_serial.clone();
                let alt_copy = group.alternate_serials.clone();
                (
                    serial_copy,
                    s.spawn(move || {
                        let mut row = inspect_single_device(&group.primary_serial, mode, fix_oem);
                        if !alt_copy.is_empty() {
                            let alt_note = format!("also via {}", alt_copy.join(", "));
                            if row.note == "Ready" {
                                row.note = format!("Ready ({})", alt_note);
                            } else {
                                row.note = format!("{}, {}", row.note, alt_note);
                            }
                        }
                        row
                    }),
                )
            })
            .collect();

        handles
            .into_iter()
            .map(|(serial_copy, h)| {
                h.join().unwrap_or_else(|_| FleetDeviceRow {
                    serial: serial_copy,
                    ok: false,
                    model: "-".into(),
                    android_sdk: "-".into(),
                    rom: "-".into(),
                    privilege: "-".into(),
                    screen: "-".into(),
                    warm_rtt_ms: 0.0,
                    webview_sockets: 0,
                    note: "Inspection worker panicked".into(),
                })
            })
            .collect()
    });

    Ok(rows)
}

fn inspect_single_device(serial: &str, mode: PrivilegeMode, fix_oem: bool) -> FleetDeviceRow {
    let flavor = probe_root_flavor(serial);
    let mut notes = Vec::new();

    if fix_oem {
        if flavor.is_root() {
            match apply_oem_fleet_tuning(serial, flavor) {
                Ok(applied) => notes.push(format!("tuned({})", applied.len())),
                Err(e) => notes.push(format!("fix-oem failed: {}", e)),
            }
        } else {
            notes.push("fix-oem skipped (unrooted)".into());
        }
    }

    match DaemonClient::connect_or_spawn(Some(serial), mode) {
        Ok(mut client) => {
            let info_raw = match client.request("info") {
                Ok(raw) => raw,
                Err(e) => {
                    return failed_row(
                        serial,
                        client.flavor.label(),
                        format!("info request failed: {}", e),
                    );
                }
            };
            let v = match check_agent_ok(&info_raw) {
                Ok(val) => val,
                Err(e) => {
                    return failed_row(serial, client.flavor.label(), format!("info error: {}", e));
                }
            };

            // Measure warm ping RTT and verify the daemon responds cleanly
            let t_warm = Instant::now();
            if let Err(e) = client.ping() {
                return failed_row(
                    serial,
                    client.flavor.label(),
                    format!("warm ping failed: {}", e),
                );
            }
            let warm_rtt_ms = t_warm.elapsed().as_secs_f64() * 1000.0;

            let wv_count = match client.request("webviews").and_then(|r| check_agent_ok(&r)) {
                Ok(wv_v) => wv_v
                    .get("endpoints")
                    .and_then(|a| a.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0),
                Err(e) => {
                    notes.push(format!("webviews_err={}", e));
                    0
                }
            };

            let brand = v.get("brand").and_then(|x| x.as_str()).unwrap_or("");
            let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("-");
            let release = v.get("release").and_then(|x| x.as_str()).unwrap_or("?");
            let sdk = v.get("sdk").and_then(|x| x.as_i64()).unwrap_or(0);
            let rom = v.get("rom").and_then(|x| x.as_str()).unwrap_or("-");
            let sw = v.get("screenW").and_then(|x| x.as_i64()).unwrap_or(0);
            let sh = v.get("screenH").and_then(|x| x.as_i64()).unwrap_or(0);
            let displays = v.get("displays").and_then(|x| x.as_str()).unwrap_or("0");

            if displays.contains(',') {
                notes.push(format!("displays=[{}]", displays));
            }
            if wv_count > 0 {
                notes.push(format!("cdp_sockets={}", wv_count));
            }

            let full_model = format!("{} {}", brand, model).trim().to_string();

            FleetDeviceRow {
                serial: serial.to_string(),
                ok: true,
                model: if full_model.is_empty() {
                    "-".into()
                } else {
                    full_model
                },
                android_sdk: format!("Android {} (API {})", release, sdk),
                rom: rom.to_string(),
                privilege: client.flavor.label().to_string(),
                screen: if sw > 0 && sh > 0 {
                    format!("{}x{}", sw, sh)
                } else {
                    "-".into()
                },
                warm_rtt_ms,
                webview_sockets: wv_count,
                note: if notes.is_empty() {
                    "Ready".into()
                } else {
                    notes.join(", ")
                },
            }
        }
        Err(e) => failed_row(serial, flavor.label(), e),
    }
}

fn failed_row(serial: &str, privilege: &str, error: String) -> FleetDeviceRow {
    FleetDeviceRow {
        serial: serial.to_string(),
        ok: false,
        model: "-".into(),
        android_sdk: "-".into(),
        rom: "-".into(),
        privilege: privilege.to_string(),
        screen: "-".into(),
        warm_rtt_ms: 0.0,
        webview_sockets: 0,
        note: format!("ERROR: {}", error),
    }
}

fn parse_visual_stop_outcome(val: &Value) -> (String, Option<u16>, Option<bool>, Option<String>) {
    let status = val
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("absent")
        .to_string();
    let port = val
        .get("port")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok());
    let display_restored = val.get("displayRestored").and_then(|v| v.as_bool());
    let err = if status != "stopped" && status != "absent" {
        Some(format!(
            "visual deck did not confirm clean stop (status={})",
            status
        ))
    } else if display_restored == Some(false) {
        Some(
            "physical display power was not restored during visual deck shutdown (displayRestored=false)"
                .to_string(),
        )
    } else {
        None
    };
    (status, port, display_restored, err)
}

fn stop_visual_deck_for_operator(
    serial: &str,
) -> (String, Option<u16>, Option<bool>, Option<String>) {
    match live::stop_background_visual_deck_for_agent(Some(serial), None) {
        Ok(val) => parse_visual_stop_outcome(&val),
        Err(e) if e.contains("DROID_USER_IN_CONTROL") || e.contains("HUMAN_IN_CONTROL") => {
            // `fleet stop-all` is an explicit operator teardown command;
            // fall back to direct shutdown if a human takeover gate was open.
            match live::stop_background_visual_deck(Some(serial)) {
                Ok(Some(p)) => ("stopped".to_string(), Some(p), None, None),
                Ok(None) => ("absent".to_string(), None, None, None),
                Err(e2) => {
                    let disp = if e2.contains("displayRestored=false")
                        || e2.to_ascii_lowercase().contains("display")
                            && e2.to_ascii_lowercase().contains("restor")
                    {
                        Some(false)
                    } else {
                        None
                    };
                    (
                        "failed".to_string(),
                        None,
                        disp,
                        Some(format!("visual deck: {}", e2)),
                    )
                }
            }
        }
        Err(e) => (
            "failed".to_string(),
            None,
            None,
            Some(format!("visual deck: {}", e)),
        ),
    }
}

/// Evaluates whether it is safe to `pkill` the on-device micro-agent after visual deck teardown.
/// If `displayRestored == Some(false)` and the direct wake/restore attempt also fails, returns
/// `should_stop_daemon = false` so the on-device 120s black-screen watchdog stays alive (`X-BUG-P1-16`).
fn reconcile_display_restore_before_daemon_stop<F>(
    serial: &str,
    initial_display_restored: Option<bool>,
    direct_restore_fn: F,
) -> (Option<bool>, bool, Option<String>)
where
    F: FnOnce() -> Result<(), String>,
{
    if initial_display_restored != Some(false) {
        return (initial_display_restored, true, None);
    }

    match direct_restore_fn() {
        Ok(()) => {
            eprintln!(
                "[DroidDOM Warning] Visual Deck on {} reported displayRestored=false; recovered physical display via direct `screen_power on` before daemon stop.",
                serial
            );
            (Some(true), true, None)
        }
        Err(restore_err) => {
            let warning = format!(
                "displayRestored=false and direct display restore failed ({}); preserved on-device micro-agent (did NOT pkill) so its 120s watchdog can auto-restore the screen. Recovery: run `droiddom -s {} screen-power on` or press the hardware Power button",
                restore_err, serial
            );
            eprintln!("[DroidDOM WARNING] {}: {}", serial, warning);
            (Some(false), false, Some(warning))
        }
    }
}

pub fn stop_all_fleet_detailed() -> Result<Vec<FleetStopOutcome>, String> {
    let groups = resolve_deduped_online_groups()?;
    if groups.is_empty() {
        return Ok(Vec::new());
    }

    let outcomes: Vec<FleetStopOutcome> = thread::scope(|s| {
        let handles: Vec<_> = groups
            .iter()
            .map(|group| {
                let serial_copy = group.primary_serial.clone();
                (
                    serial_copy,
                    s.spawn(move || {
                        let serial = &group.primary_serial;
                        let mut errs = Vec::new();
                        let (
                            mut visual_status,
                            mut stopped_visual_port,
                            mut display_restored,
                            maybe_err,
                        ) = stop_visual_deck_for_operator(serial);
                        if let Some(err) = maybe_err
                            && display_restored != Some(false)
                        {
                            errs.push(err);
                        }

                        // Also stop any visual deck registered under an alternate transport alias of the same phone
                        for alt in &group.alternate_serials {
                            let (alt_st, alt_port, alt_disp, alt_err) =
                                stop_visual_deck_for_operator(alt);
                            if stopped_visual_port.is_none() && alt_port.is_some() {
                                stopped_visual_port = alt_port;
                            }
                            if visual_status == "absent" && alt_st != "absent" {
                                visual_status = alt_st;
                            }
                            if alt_disp == Some(false) {
                                display_restored = Some(false);
                            } else if display_restored.is_none() && alt_disp.is_some() {
                                display_restored = alt_disp;
                            }
                            if let Some(err) = alt_err
                                && alt_disp != Some(false)
                            {
                                errs.push(format!("{} ({})", err, alt));
                            }
                        }

                        let (final_disp, should_stop_daemon, watchdog_err) =
                            reconcile_display_restore_before_daemon_stop(
                                serial,
                                display_restored,
                                || {
                                    try_direct_display_restore(serial, PrivilegeMode::Auto).or_else(
                                        |first_err| {
                                            for alt in &group.alternate_serials {
                                                if try_direct_display_restore(
                                                    alt,
                                                    PrivilegeMode::Auto,
                                                )
                                                .is_ok()
                                                {
                                                    return Ok(());
                                                }
                                            }
                                            Err(first_err)
                                        },
                                    )
                                },
                            );

                        if let Some(w_err) = watchdog_err {
                            errs.push(w_err);
                        }

                        let daemon_stopped = if should_stop_daemon {
                            match stop_daemon(Some(serial)) {
                                Ok(_) => {
                                    for alt in &group.alternate_serials {
                                        crate::adb::invalidate_device_caches(alt);
                                    }
                                    true
                                }
                                Err(e) => {
                                    errs.push(format!("daemon: {}", e));
                                    false
                                }
                            }
                        } else {
                            false
                        };

                        FleetStopOutcome {
                            serial: serial.clone(),
                            ok: errs.is_empty() && daemon_stopped,
                            stopped_visual_port,
                            visual_status,
                            display_restored: final_disp,
                            daemon_stopped,
                            error: if errs.is_empty() {
                                None
                            } else {
                                Some(errs.join("; "))
                            },
                        }
                    }),
                )
            })
            .collect();

        handles
            .into_iter()
            .map(|(serial_copy, h)| {
                h.join().unwrap_or_else(|_| FleetStopOutcome {
                    serial: serial_copy,
                    ok: false,
                    stopped_visual_port: None,
                    visual_status: "failed".into(),
                    display_restored: None,
                    daemon_stopped: false,
                    error: Some("Stop worker panicked".into()),
                })
            })
            .collect()
    });

    Ok(outcomes)
}

#[allow(dead_code)]
pub fn stop_all_fleet() -> Result<Vec<String>, String> {
    let outcomes = stop_all_fleet_detailed()?;
    let failures: Vec<String> = outcomes
        .iter()
        .filter(|o| !o.ok)
        .map(|o| {
            format!(
                "{}: {}",
                o.serial,
                o.error.as_deref().unwrap_or("unknown error")
            )
        })
        .collect();
    if !failures.is_empty() {
        return Err(format!(
            "Failed stopping {} of {} device(s): {}",
            failures.len(),
            outcomes.len(),
            failures.join(" | ")
        ));
    }
    Ok(outcomes.into_iter().map(|o| o.serial).collect())
}

pub fn generate_compat_matrix_markdown(matrix_dir: &Path) -> Result<String, String> {
    if !matrix_dir.exists() {
        return Err(format!("Directory not found: {}", matrix_dir.display()));
    }
    let mut entries: Vec<Value> = Vec::new();
    for entry in fs::read_dir(matrix_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json")
            && let Ok(txt) = fs::read_to_string(&p)
            && let Ok(val) = serde_json::from_str::<Value>(&txt)
        {
            entries.push(val);
        }
    }

    entries.sort_by_key(|v| -(v.get("sdkInt").and_then(|x| x.as_i64()).unwrap_or(0)));

    let mut md = String::new();
    md.push_str("# Android Framework Signature Compatibility Matrix\n\n");
    md.push_str("## Verification Scope\n\n");
    md.push_str("- **Signature-verified hardware (table below)**: Physical Android 15-17 (`API 35-37`) devices dumped directly via `droiddom fleet compat-report` under rooted (`adb-root` / `KernelSU`) test setups.\n");
    md.push_str("- **API-compatible target range**: DroidDOM targets Android 10-17 (`API 29-37`) across both unrooted `shell (uid=2000)` and rooted (`adb-root`, `Magisk`, `KernelSU`, `APatch`) privilege tiers using reflection fallbacks on older APIs (`API 29-34` are API-targeted rather than represented by signature dumps below).\n");
    md.push_str("- **Streaming framerate cap**: Desktop overlay presets cap at `60fps` (`Eco 720p/30fps`, `Balanced 1080p/60fps`, `HD 1440p/60fps`).\n\n");
    md.push_str("| Device | Android / SDK | OS Build | Looper Ctor | Connect Flags | Multi-Display | Tri-State Checked | Expanded State | Supplemental Desc | Data Sensitive | Embedded Host Win |\n");
    md.push_str(
        "| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |\n",
    );

    let yn = |v: &Value, k: &str| -> &'static str {
        if v.pointer(&format!("/signatures/{}", k))
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
        {
            "Yes"
        } else {
            "-"
        }
    };

    for e in &entries {
        let brand = e.get("brand").and_then(|x| x.as_str()).unwrap_or("-");
        let model = e.get("model").and_then(|x| x.as_str()).unwrap_or("-");
        let rel = e
            .get("androidRelease")
            .and_then(|x| x.as_str())
            .unwrap_or("-");
        let sdk = e.get("sdkInt").and_then(|x| x.as_i64()).unwrap_or(0);
        let disp = e.get("displayId").and_then(|x| x.as_str()).unwrap_or("-");

        md.push_str(&format!(
            "| **{} {}** | Android {} (`API {}`) | `{}` | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            brand,
            model,
            rel,
            sdk,
            disp,
            yn(e, "uiAutomationLooperCtor"),
            yn(e, "uiAutomationConnectFlags"),
            yn(e, "getWindowsOnAllDisplays"),
            yn(e, "checkedTriStateInt"),
            yn(e, "expandedStateApi"),
            yn(e, "supplementalDescription"),
            yn(e, "accessibilityDataSensitive"),
            yn(e, "embeddedUiHostWindowId"),
        ));
    }

    let out_file = matrix_dir.join("COMPAT_MATRIX.md");
    fs::write(&out_file, &md).map_err(|e| e.to_string())?;
    Ok(out_file.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_parse_visual_stop_outcome_confirms_status_and_display_restore() {
        let (st, port, disp, err) = parse_visual_stop_outcome(&json!({
            "status": "stopped",
            "port": 49152,
            "displayRestored": true
        }));
        assert_eq!(st, "stopped");
        assert_eq!(port, Some(49152));
        assert_eq!(disp, Some(true));
        assert!(err.is_none());

        let (st2, port2, disp2, err2) = parse_visual_stop_outcome(&json!({
            "status": "absent"
        }));
        assert_eq!(st2, "absent");
        assert_eq!(port2, None);
        assert_eq!(disp2, None);
        assert!(err2.is_none());

        let (st3, _port3, disp3, err3) = parse_visual_stop_outcome(&json!({
            "status": "failed",
            "port": 49153,
            "displayRestored": false
        }));
        assert_eq!(st3, "failed");
        assert_eq!(disp3, Some(false));
        assert!(err3.unwrap().contains("failed"));

        // `status: "stopped"` with `displayRestored: false` MUST also surface an explicit error (`X-BUG-P1-16`)
        let (st4, port4, disp4, err4) = parse_visual_stop_outcome(&json!({
            "status": "stopped",
            "port": 49154,
            "displayRestored": false
        }));
        assert_eq!(st4, "stopped");
        assert_eq!(port4, Some(49154));
        assert_eq!(disp4, Some(false));
        assert!(err4.unwrap().contains("displayRestored=false"));
    }

    #[test]
    fn test_dedup_online_device_groups_prefers_usb_over_wifi_and_preserves_unknown_hw() {
        let devices = vec![
            // Wi-Fi listed BEFORE USB for same physical phone HW_PHONE_A -> USB MUST be promoted to primary!
            AdbDeviceInfo {
                serial: "192.168.1.50:5555".into(),
                state: "device".into(),
                transport: "wifi".into(),
                model: "Pixel_9".into(),
                product: "pixel".into(),
                android_version: "16".into(),
                hw_serial: "HW_PHONE_A".into(),
            },
            AdbDeviceInfo {
                serial: "USB_PHONE_A".into(),
                state: "device".into(),
                transport: "usb".into(),
                model: "Pixel_9".into(),
                product: "pixel".into(),
                android_version: "16".into(),
                hw_serial: "HW_PHONE_A".into(),
            },
            // Distinct wireless-only phone HW_PHONE_B
            AdbDeviceInfo {
                serial: "192.168.1.60:5555".into(),
                state: "device".into(),
                transport: "wifi".into(),
                model: "Xiaomi_15".into(),
                product: "mi".into(),
                android_version: "17".into(),
                hw_serial: "HW_PHONE_B".into(),
            },
            // Two online devices with empty `hw_serial` MUST NOT be merged blindly
            AdbDeviceInfo {
                serial: "UNKNOWN_HW_1".into(),
                state: "device".into(),
                transport: "usb".into(),
                model: String::new(),
                product: String::new(),
                android_version: String::new(),
                hw_serial: String::new(),
            },
            AdbDeviceInfo {
                serial: "UNKNOWN_HW_2".into(),
                state: "device".into(),
                transport: "usb".into(),
                model: String::new(),
                product: String::new(),
                android_version: String::new(),
                hw_serial: String::new(),
            },
            // Offline/unauthorized rows are excluded from online probe targets
            AdbDeviceInfo {
                serial: "OFFLINE_SER".into(),
                state: "offline".into(),
                transport: "usb".into(),
                model: String::new(),
                product: String::new(),
                android_version: String::new(),
                hw_serial: "HW_PHONE_A".into(),
            },
        ];

        let groups = dedup_online_device_groups(&devices);
        assert_eq!(groups.len(), 4);

        assert_eq!(groups[0].primary_serial, "USB_PHONE_A");
        assert!(groups[0].primary_is_usb);
        assert_eq!(groups[0].hw_serial, "HW_PHONE_A");
        assert_eq!(
            groups[0].alternate_serials,
            vec!["192.168.1.50:5555".to_string()]
        );

        assert_eq!(groups[1].primary_serial, "192.168.1.60:5555");
        assert!(!groups[1].primary_is_usb);
        assert_eq!(groups[1].hw_serial, "HW_PHONE_B");
        assert!(groups[1].alternate_serials.is_empty());

        assert_eq!(groups[2].primary_serial, "UNKNOWN_HW_1");
        assert_eq!(groups[3].primary_serial, "UNKNOWN_HW_2");
    }

    #[test]
    fn test_reconcile_display_restore_preserves_watchdog_when_restore_fails() {
        // 1. Display already restored (or no visual deck active) -> safe to stop daemon
        let (disp_ok, stop_ok, err_ok) =
            reconcile_display_restore_before_daemon_stop("SER1", Some(true), || {
                unreachable!("must not run fallback when displayRestored == Some(true)")
            });
        assert_eq!(disp_ok, Some(true));
        assert!(stop_ok);
        assert!(err_ok.is_none());

        // 2. displayRestored == Some(false), direct restore succeeds -> safe to stop daemon
        let (disp_rec, stop_rec, err_rec) =
            reconcile_display_restore_before_daemon_stop("SER2", Some(false), || Ok(()));
        assert_eq!(disp_rec, Some(true));
        assert!(stop_rec);
        assert!(err_rec.is_none());

        // 3. displayRestored == Some(false), direct restore ALSO fails -> MUST NOT pkill 120s watchdog!
        let (disp_fail, stop_fail, err_fail) =
            reconcile_display_restore_before_daemon_stop("SER3", Some(false), || {
                Err("socket timeout".into())
            });
        assert_eq!(disp_fail, Some(false));
        assert!(
            !stop_fail,
            "must preserve micro-agent so 120s black-screen watchdog stays alive"
        );
        let msg = err_fail.expect("expected prominent recovery warning");
        assert!(msg.contains("120s watchdog"));
        assert!(msg.contains("screen-power on"));
    }
}
