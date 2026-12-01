use crate::adb::{
    DaemonClient, PrivilegeMode, apply_oem_fleet_tuning, check_agent_ok, list_online_serials,
    probe_root_flavor, stop_daemon,
};
use crate::live;
use serde::{Deserialize, Serialize};
use serde_json::Value;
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
    pub error: Option<String>,
}

pub fn inspect_fleet_parallel(
    mode: PrivilegeMode,
    fix_oem: bool,
) -> Result<Vec<FleetDeviceRow>, String> {
    let serials = list_online_serials()?;
    if serials.is_empty() {
        return Ok(Vec::new());
    }

    let rows: Vec<FleetDeviceRow> = thread::scope(|s| {
        let handles: Vec<_> = serials
            .iter()
            .map(|serial| {
                let serial_copy = serial.clone();
                (
                    serial_copy,
                    s.spawn(move || inspect_single_device(serial, mode, fix_oem)),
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

pub fn stop_all_fleet_detailed() -> Result<Vec<FleetStopOutcome>, String> {
    let serials = list_online_serials()?;
    if serials.is_empty() {
        return Ok(Vec::new());
    }

    let outcomes: Vec<FleetStopOutcome> = thread::scope(|s| {
        let handles: Vec<_> = serials
            .iter()
            .map(|serial| {
                let serial_copy = serial.clone();
                (
                    serial_copy,
                    s.spawn(move || {
                        let mut errs = Vec::new();
                        let stopped_visual_port =
                            match live::stop_background_visual_deck(Some(serial)) {
                                Ok(p) => p,
                                Err(e) => {
                                    errs.push(format!("visual deck: {}", e));
                                    None
                                }
                            };
                        if let Err(e) = stop_daemon(Some(serial)) {
                            errs.push(format!("daemon: {}", e));
                        }
                        FleetStopOutcome {
                            serial: serial.clone(),
                            ok: errs.is_empty(),
                            stopped_visual_port,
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
