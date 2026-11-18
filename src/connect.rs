use crate::skill_doc::DROIDDOM_SKILL_GUIDE;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTarget {
    ClaudeCode,
    Codex,
    KimiCode,
    Grok,
    OpenCode,
    CcSwitch,
    Cursor,
    Windsurf,
    ClaudeDesktop,
    Antigravity,
    OpenClaw,
    All,
}

impl AgentTarget {
    pub fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" => Ok(Self::ClaudeCode),
            "codex" | "openai-codex" => Ok(Self::Codex),
            "kimi" | "kimi-code" | "kimicode" => Ok(Self::KimiCode),
            "grok" | "grok-cli" => Ok(Self::Grok),
            "opencode" | "open-code" => Ok(Self::OpenCode),
            "cc-switch" | "ccswitch" => Ok(Self::CcSwitch),
            "cursor" => Ok(Self::Cursor),
            "windsurf" => Ok(Self::Windsurf),
            "claude-desktop" | "claudedesktop" => Ok(Self::ClaudeDesktop),
            "antigravity" | "agy" | "gemini" => Ok(Self::Antigravity),
            "openclaw" | "agents" | "skill" => Ok(Self::OpenClaw),
            "all" => Ok(Self::All),
            other => Err(format!(
                "Unknown agent target '{}'. Supported: claude-code, codex, kimi-code, grok, opencode, cc-switch, cursor, windsurf, claude-desktop, antigravity, openclaw, all",
                other
            )),
        }
    }
}

fn home_dir() -> Result<PathBuf, String> {
    if let Ok(h) = env::var("USERPROFILE")
        && !h.is_empty()
    {
        return Ok(PathBuf::from(h));
    }
    if let Ok(h) = env::var("HOME")
        && !h.is_empty()
    {
        return Ok(PathBuf::from(h));
    }
    Err("Could not resolve user home directory".into())
}

fn current_binary_path() -> String {
    env::current_exe()
        .ok()
        .map(|p| {
            let s = p.to_string_lossy().to_string();
            s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/")
        })
        .unwrap_or_else(|| "droiddom".to_string())
}

fn claude_desktop_config_path(home: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = env::var("APPDATA") {
            return PathBuf::from(appdata)
                .join("Claude")
                .join("claude_desktop_config.json");
        }
        home.join("AppData")
            .join("Roaming")
            .join("Claude")
            .join("claude_desktop_config.json")
    }
    #[cfg(target_os = "macos")]
    {
        home.join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude_desktop_config.json")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        home.join(".config")
            .join("Claude")
            .join("claude_desktop_config.json")
    }
}

fn mcp_args(visual: bool) -> Vec<&'static str> {
    if visual {
        vec!["mcp", "--visual"]
    } else {
        vec!["mcp"]
    }
}

pub fn print_connect_status() -> Result<(), String> {
    let home = home_dir()?;
    let bin = current_binary_path();

    let rows: Vec<(&str, PathBuf, PathBuf, &str)> = vec![
        (
            "Claude Code",
            home.join(".claude"),
            home.join(".claude")
                .join("skills")
                .join("droiddom")
                .join("SKILL.md"),
            "SKILL.md + MCP Ready",
        ),
        (
            "OpenAI Codex",
            home.join(".codex"),
            home.join(".codex")
                .join("skills")
                .join("droiddom")
                .join("SKILL.md"),
            "SKILL.md + config.toml MCP",
        ),
        (
            "Kimi Code",
            home.join(".kimi-code"),
            home.join(".kimi-code").join("mcp.json"),
            "SKILL.md + mcp.json",
        ),
        (
            "Grok CLI",
            home.join(".grok"),
            home.join(".grok")
                .join("skills")
                .join("droiddom")
                .join("SKILL.md"),
            "SKILL.md",
        ),
        (
            "OpenCode",
            home.join(".opencode"),
            home.join(".opencode").join("mcp_config.json"),
            "SKILL.md + mcp_config.json",
        ),
        (
            "Cursor IDE",
            home.join(".cursor"),
            home.join(".cursor").join("mcp.json"),
            "MCP stdio (JSON-RPC 2.0)",
        ),
        (
            "Windsurf",
            home.join(".codeium").join("windsurf"),
            home.join(".codeium")
                .join("windsurf")
                .join("mcp_config.json"),
            "MCP stdio (JSON-RPC 2.0)",
        ),
        (
            "Claude Desktop",
            claude_desktop_config_path(&home)
                .parent()
                .unwrap_or(&home)
                .to_path_buf(),
            claude_desktop_config_path(&home),
            "MCP stdio (JSON-RPC 2.0)",
        ),
        (
            "Antigravity",
            home.join(".gemini"),
            home.join(".gemini")
                .join("config")
                .join("skills")
                .join("droiddom")
                .join("SKILL.md"),
            "SKILL.md",
        ),
        (
            "cc-switch",
            home.join(".cc-switch"),
            home.join(".cc-switch")
                .join("skills")
                .join("droiddom")
                .join("SKILL.md"),
            "Shared SKILL.md",
        ),
        (
            "OpenClaw / Generic",
            home.join(".agents"),
            home.join(".agents")
                .join("skills")
                .join("droiddom")
                .join("SKILL.md"),
            "Universal SKILL.md",
        ),
    ];

    println!("╔══════════════════════════════════════════════════════════════════════════╗");
    println!("║  DroidDOM Multi-Agent Integration Radar                                  ║");
    println!("╠══════════════════════════════════════════════════════════════════════════╣");
    println!("║  Binary : {}", bin);
    println!("╚══════════════════════════════════════════════════════════════════════════╝");
    println!();
    println!(
        "| {:<18} | {:<10} | {:<14} | {:<28} |",
        "AI Agent", "Installed", "DroidDOM", "Integration Mode"
    );
    println!("|--------------------|------------|----------------|------------------------------|");

    for (name, base_dir, check_file, kind) in rows {
        let installed = base_dir.exists();
        let wired = if check_file.extension().and_then(|e| e.to_str()) == Some("json") {
            fs::read_to_string(&check_file)
                .map(|c| c.contains("\"droiddom\""))
                .unwrap_or(false)
        } else {
            check_file.exists()
        };
        println!(
            "| {:<18} | {:<10} | {:<14} | {:<28} |",
            name,
            if installed { "YES" } else { "-" },
            if wired { "CONNECTED ✓" } else { "Not wired" },
            kind
        );
    }
    println!();
    println!(
        "Tip: Run `droiddom --visual connect all` to wire every installed AI agent automatically."
    );
    Ok(())
}

pub fn print_connect_snippets(visual: bool) {
    let bin = current_binary_path();
    let args = mcp_args(visual);
    let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "[\"mcp\"]".into());
    let flag_tail = if visual { " --visual" } else { "" };

    println!("# === 1. Claude Code (CLI + SKILL.md + MCP) ===");
    println!(
        "claude mcp add --scope user droiddom -- \"{}\" mcp{}",
        bin, flag_tail
    );
    println!(
        "# Or zero-overhead Skill mode: copy SKILL.md -> ~/.claude/skills/droiddom/SKILL.md\n"
    );

    println!("# === 2. OpenAI Codex CLI (`~/.codex/config.toml` or CLI) ===");
    println!("codex mcp add droiddom -- \"{}\" mcp{}", bin, flag_tail);
    println!("# Or in ~/.codex/config.toml:");
    println!("[mcp_servers.droiddom]");
    println!("command = \"{}\"", bin);
    println!("args = {}\n", args_json);

    println!(
        "# === 3. Cursor / Kimi Code / OpenCode / Claude Desktop / Windsurf / Cherry Studio / DeepSeek ==="
    );
    let snippet = json!({
        "mcpServers": {
            "droiddom": {
                "command": bin,
                "args": args
            }
        }
    });
    println!(
        "{}\n",
        serde_json::to_string_pretty(&snippet).unwrap_or_default()
    );
}

fn write_skill_file(skill_md_path: &Path, dry_run: bool) -> Result<String, String> {
    if dry_run {
        return Ok(format!(
            "[DRY-RUN] Would write SKILL.md -> {}",
            skill_md_path.display()
        ));
    }
    if let Some(parent) = skill_md_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bin = current_binary_path();
    let customized = format!(
        "{}\n## Installed Binary Path\n\n`droiddom` is installed on `PATH` (exact binary: `{}`).\n",
        DROIDDOM_SKILL_GUIDE.trim_end(),
        bin
    );
    fs::write(skill_md_path, customized).map_err(|e| e.to_string())?;
    Ok(format!("Installed SKILL.md -> {}", skill_md_path.display()))
}

fn upsert_mcp_json_file(json_path: &Path, visual: bool, dry_run: bool) -> Result<String, String> {
    let bin = current_binary_path();
    let args = mcp_args(visual);

    if dry_run {
        return Ok(format!(
            "[DRY-RUN] Would register mcpServers.droiddom ({:?}) in {}",
            args,
            json_path.display()
        ));
    }

    if let Some(parent) = json_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let mut root: Value = if json_path.exists() {
        let raw = fs::read_to_string(json_path).map_err(|e| e.to_string())?;
        let bak = json_path.with_extension("json.droiddom.bak");
        let _ = fs::write(&bak, &raw);
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).map_err(|e| {
                format!(
                    "Refusing to overwrite malformed JSON {}: {}",
                    json_path.display(),
                    e
                )
            })?
        }
    } else {
        json!({})
    };

    if !root.is_object() {
        return Err(format!(
            "Expected JSON object root in {}",
            json_path.display()
        ));
    }
    let obj = root.as_object_mut().unwrap();
    let servers = obj.entry("mcpServers").or_insert_with(|| json!({}));
    if let Some(srv_map) = servers.as_object_mut() {
        srv_map.insert(
            "droiddom".to_string(),
            json!({
                "command": bin,
                "args": args
            }),
        );
    }

    let formatted = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    fs::write(json_path, formatted).map_err(|e| e.to_string())?;
    Ok(format!(
        "Wired mcpServers.droiddom -> {}",
        json_path.display()
    ))
}

fn upsert_codex_toml(toml_path: &Path, visual: bool, dry_run: bool) -> Result<String, String> {
    let bin = current_binary_path();
    let args = mcp_args(visual);
    let args_str = serde_json::to_string(&args).unwrap_or_else(|_| "[\"mcp\"]".into());
    let new_section = format!(
        "[mcp_servers.droiddom]\ncommand = \"{}\"\nargs = {}\n",
        bin, args_str
    );

    if dry_run {
        return Ok(format!(
            "[DRY-RUN] Would upsert [mcp_servers.droiddom] in {}",
            toml_path.display()
        ));
    }
    if !toml_path.exists() {
        if let Some(parent) = toml_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(toml_path, &new_section).map_err(|e| e.to_string())?;
        return Ok(format!(
            "Created [mcp_servers.droiddom] -> {}",
            toml_path.display()
        ));
    }

    let raw = fs::read_to_string(toml_path).map_err(|e| e.to_string())?;
    let bak = toml_path.with_extension("toml.droiddom.bak");
    let _ = fs::write(&bak, &raw);

    let updated = if let Some(start) = raw.find("[mcp_servers.droiddom]") {
        let rest = &raw[start + "[mcp_servers.droiddom]".len()..];
        let end_rel = rest.find("\n[").map(|i| i + 1).unwrap_or(rest.len());
        let end = start + "[mcp_servers.droiddom]".len() + end_rel;
        format!(
            "{}{}\n{}",
            &raw[..start],
            new_section.trim_end(),
            &raw[end..]
        )
    } else {
        format!("{}\n\n{}", raw.trim_end(), new_section)
    };

    fs::write(toml_path, updated).map_err(|e| e.to_string())?;
    Ok(format!(
        "Wired [mcp_servers.droiddom] -> {}",
        toml_path.display()
    ))
}

pub fn connect_agent(
    target: AgentTarget,
    visual: bool,
    dry_run: bool,
) -> Result<Vec<String>, String> {
    let home = home_dir()?;
    let mut actions = Vec::new();

    let targets = if target == AgentTarget::All {
        vec![
            AgentTarget::ClaudeCode,
            AgentTarget::Codex,
            AgentTarget::KimiCode,
            AgentTarget::Grok,
            AgentTarget::OpenCode,
            AgentTarget::CcSwitch,
            AgentTarget::Cursor,
            AgentTarget::Windsurf,
            AgentTarget::ClaudeDesktop,
            AgentTarget::Antigravity,
            AgentTarget::OpenClaw,
        ]
    } else {
        vec![target]
    };

    for t in targets {
        match t {
            AgentTarget::ClaudeCode => {
                if target == AgentTarget::All && !home.join(".claude").exists() {
                    continue;
                }
                let skill = home
                    .join(".claude")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md");
                actions.push(write_skill_file(&skill, dry_run)?);
            }
            AgentTarget::Codex => {
                if target == AgentTarget::All && !home.join(".codex").exists() {
                    continue;
                }
                let skill = home
                    .join(".codex")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md");
                actions.push(write_skill_file(&skill, dry_run)?);
                let cfg_toml = home.join(".codex").join("config.toml");
                actions.push(upsert_codex_toml(&cfg_toml, visual, dry_run)?);
            }
            AgentTarget::KimiCode => {
                if target == AgentTarget::All && !home.join(".kimi-code").exists() {
                    continue;
                }
                let skill = home
                    .join(".kimi-code")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md");
                actions.push(write_skill_file(&skill, dry_run)?);
                let mcp_json = home.join(".kimi-code").join("mcp.json");
                actions.push(upsert_mcp_json_file(&mcp_json, visual, dry_run)?);
            }
            AgentTarget::Grok => {
                if target == AgentTarget::All && !home.join(".grok").exists() {
                    continue;
                }
                let skill = home
                    .join(".grok")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md");
                actions.push(write_skill_file(&skill, dry_run)?);
            }
            AgentTarget::OpenCode => {
                let oc_home = home.join(".opencode");
                let oc_cfg = home.join(".config").join("opencode");
                if target == AgentTarget::All && !oc_home.exists() && !oc_cfg.exists() {
                    continue;
                }
                if oc_cfg.exists() || target != AgentTarget::All {
                    actions.push(write_skill_file(
                        &oc_cfg.join("skills").join("droiddom").join("SKILL.md"),
                        dry_run,
                    )?);
                }
                if oc_home.exists() || target != AgentTarget::All {
                    actions.push(upsert_mcp_json_file(
                        &oc_home.join("mcp_config.json"),
                        visual,
                        dry_run,
                    )?);
                }
            }
            AgentTarget::CcSwitch => {
                if target == AgentTarget::All && !home.join(".cc-switch").exists() {
                    continue;
                }
                let skill = home
                    .join(".cc-switch")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md");
                actions.push(write_skill_file(&skill, dry_run)?);
            }
            AgentTarget::Cursor => {
                if target == AgentTarget::All && !home.join(".cursor").exists() {
                    continue;
                }
                let mcp_json = home.join(".cursor").join("mcp.json");
                actions.push(upsert_mcp_json_file(&mcp_json, visual, dry_run)?);
            }
            AgentTarget::Windsurf => {
                let ws_dir = home.join(".codeium").join("windsurf");
                if target == AgentTarget::All && !ws_dir.exists() {
                    continue;
                }
                actions.push(upsert_mcp_json_file(
                    &ws_dir.join("mcp_config.json"),
                    visual,
                    dry_run,
                )?);
            }
            AgentTarget::ClaudeDesktop => {
                let cfg = claude_desktop_config_path(&home);
                if target == AgentTarget::All && !cfg.parent().map(|p| p.exists()).unwrap_or(false)
                {
                    continue;
                }
                actions.push(upsert_mcp_json_file(&cfg, visual, dry_run)?);
            }
            AgentTarget::Antigravity => {
                if target == AgentTarget::All && !home.join(".gemini").exists() {
                    continue;
                }
                let skill = home
                    .join(".gemini")
                    .join("config")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md");
                actions.push(write_skill_file(&skill, dry_run)?);
            }
            AgentTarget::OpenClaw => {
                let skill = home
                    .join(".agents")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md");
                actions.push(write_skill_file(&skill, dry_run)?);
            }
            AgentTarget::All => {}
        }
    }

    Ok(actions)
}

/// Launch any Android app package, Settings screen alias, explicit Activity component, or URI deep-link.
pub fn open_target_on_device(serial: &str, raw_target: &str) -> Result<String, String> {
    let target = raw_target.trim();
    if target.is_empty() {
        return Err("Target cannot be empty (pass a URL, settings alias, or package name)".into());
    }

    let lower = target.to_ascii_lowercase();

    let settings_intent = match lower.as_str() {
        "settings" => Some("android.settings.SETTINGS"),
        "wifi" | "wlan" => Some("android.settings.WIFI_SETTINGS"),
        "bluetooth" | "bt" => Some("android.settings.BLUETOOTH_SETTINGS"),
        "display" => Some("android.settings.DISPLAY_SETTINGS"),
        "sound" | "audio" => Some("android.settings.SOUND_SETTINGS"),
        "battery" => Some("android.settings.BATTERY_SAVER_SETTINGS"),
        "apps" | "applications" => Some("android.settings.APPLICATION_SETTINGS"),
        "about" | "device-info" | "about-phone" => Some("android.settings.DEVICE_INFO_SETTINGS"),
        "location" => Some("android.settings.LOCATION_SOURCE_SETTINGS"),
        "security" => Some("android.settings.SECURITY_SETTINGS"),
        "developer" | "dev" => Some("android.settings.APPLICATION_DEVELOPMENT_SETTINGS"),
        "accessibility" => Some("android.settings.ACCESSIBILITY_SETTINGS"),
        _ => None,
    };

    if let Some(intent_action) = settings_intent {
        return run_adb_shell(serial, &format!("am start -a {}", intent_action));
    }

    if target.contains("://") || lower.starts_with("tel:") || lower.starts_with("mailto:") {
        let escaped = target.replace('\'', "'\\''");
        // For http/https web URLs, prefer browsers built on standard Chromium / System WebView
        // (Chrome, Edge, Brave, Via, Firefox, Samsung Internet) that expose full AXTree @ref + href DOM,
        // avoiding OEM custom kernels (e.g. ColorOS com.heytap.browser McWebViewCore) that strip WebView DOM!
        if (lower.starts_with("http://") || lower.starts_with("https://"))
            && let Some(browser_pkg) = pick_semantic_web_browser(serial)
        {
            let out = run_adb_shell(
                serial,
                &format!(
                    "am start -p '{}' -a android.intent.action.VIEW -d '{}'",
                    browser_pkg, escaped
                ),
            )?;
            return Ok(format!(
                "Opened URL in {} (AXTree WebView DOM ready): {}",
                browser_pkg,
                out.lines().next().unwrap_or("OK")
            ));
        }
        return run_adb_shell(
            serial,
            &format!("am start -a android.intent.action.VIEW -d '{}'", escaped),
        );
    }

    if target.contains('/') {
        let escaped = target.replace('\'', "");
        return run_adb_shell(serial, &format!("am start -n '{}'", escaped));
    }

    let pkg = if target.contains('.') {
        target.to_string()
    } else {
        resolve_package_keyword(serial, &lower)?
    };

    let resolved = run_adb_shell(
        serial,
        &format!(
            "cmd package resolve-activity --brief '{}' 2>/dev/null | tail -n 1",
            pkg
        ),
    )
    .unwrap_or_default();
    let comp = resolved.trim();
    if comp.contains('/') && !comp.starts_with("No activity") {
        let out = run_adb_shell(serial, &format!("am start -n '{}'", comp))?;
        return Ok(format!(
            "Launched {} ({})",
            pkg,
            out.lines().next().unwrap_or("OK")
        ));
    }

    let out = run_adb_shell(
        serial,
        &format!("monkey -p '{}' -c android.intent.category.LAUNCHER 1", pkg),
    )?;
    Ok(format!(
        "Launched {} ({})",
        pkg,
        out.lines().last().unwrap_or("OK")
    ))
}

fn pick_semantic_web_browser(serial: &str) -> Option<String> {
    const PREFERRED_BROWSERS: &[&str] = &[
        "com.android.chrome",
        "com.chrome.beta",
        "com.chrome.dev",
        "org.chromium.chrome",
        "com.microsoft.emmx",
        "com.brave.browser",
        "com.vivaldi.browser",
        "mark.via",
        "mark.via.gp",
        "com.kiwibrowser.browser",
        "org.mozilla.firefox",
        "com.sec.android.app.sbrowser",
    ];
    let list = run_adb_shell(serial, "pm list packages").ok()?;
    for &cand in PREFERRED_BROWSERS {
        let needle = format!("package:{}", cand);
        if list.lines().any(|l| l.trim() == needle) {
            return Some(cand.to_string());
        }
    }
    None
}

fn resolve_package_keyword(serial: &str, keyword: &str) -> Result<String, String> {
    let list = run_adb_shell(serial, "pm list packages")?;
    let mut candidates: Vec<&str> = list
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .filter(|pkg| pkg.to_ascii_lowercase().contains(keyword))
        .collect();

    if candidates.is_empty() {
        return Err(format!(
            "No installed package matching '{}' found on {}",
            keyword, serial
        ));
    }
    candidates.sort_by_key(|p| (p.contains("overlay"), p.contains("provider"), p.len()));
    Ok(candidates[0].to_string())
}

fn run_adb_shell(serial: &str, shell_cmd: &str) -> Result<String, String> {
    let out = Command::new("adb")
        .args(["-s", serial, "shell", shell_cmd])
        .output()
        .map_err(|e| format!("Failed invoking adb: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() && stdout.is_empty() {
        return Err(format!("adb shell failed: {}", stderr));
    }
    Ok(if stdout.is_empty() { stderr } else { stdout })
}
