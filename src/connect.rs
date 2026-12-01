use crate::adb::{atomic_write_file, validate_serial};
use crate::adb_ops;
use crate::skill_doc::DROIDDOM_SKILL_GUIDE;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const SUPPORTED_TARGETS_LIST: &str = "status, snippet, claude-code, codex, kimi-code, grok, opencode, cc-switch, cursor, windsurf, claude-desktop, antigravity, openclaw, all";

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
    #[allow(clippy::should_implement_trait)]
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
                "Unknown agent target '{}'. Supported: {}",
                other, SUPPORTED_TARGETS_LIST
            )),
        }
    }
}

#[derive(Debug, Clone)]
enum McpConfigSpec {
    JsonFile { path: PathBuf, managed: bool },
    CodexToml { path: PathBuf },
}

#[derive(Debug, Clone)]
struct IntegrationSpec {
    target: AgentTarget,
    display_name: &'static str,
    detect_dirs: Vec<PathBuf>,
    skill_path: Option<PathBuf>,
    mcp_config: Option<McpConfigSpec>,
    note: &'static str,
}

#[derive(Debug, Clone)]
pub struct ConnectOutcome {
    pub target: &'static str,
    pub ok: bool,
    pub messages: Vec<String>,
    pub error: Option<String>,
}

fn build_integration_table(home: &Path) -> Vec<IntegrationSpec> {
    let claude_desktop_cfg = claude_desktop_config_path(home);
    let claude_desktop_dir = claude_desktop_cfg.parent().unwrap_or(home).to_path_buf();

    vec![
        IntegrationSpec {
            target: AgentTarget::ClaudeCode,
            display_name: "Claude Code",
            detect_dirs: vec![home.join(".claude")],
            skill_path: Some(
                home.join(".claude")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: Some(McpConfigSpec::JsonFile {
                path: home.join(".claude.json"),
                managed: false, // Claude Code manages user MCP via `claude mcp add`
            }),
            note: "connect writes SKILL.md; wire MCP via `claude mcp add`",
        },
        IntegrationSpec {
            target: AgentTarget::Codex,
            display_name: "OpenAI Codex",
            detect_dirs: vec![home.join(".codex")],
            skill_path: Some(
                home.join(".codex")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: Some(McpConfigSpec::CodexToml {
                path: home.join(".codex").join("config.toml"),
            }),
            note: "SKILL.md + config.toml",
        },
        IntegrationSpec {
            target: AgentTarget::KimiCode,
            display_name: "Kimi Code",
            detect_dirs: vec![home.join(".kimi-code")],
            skill_path: Some(
                home.join(".kimi-code")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: Some(McpConfigSpec::JsonFile {
                path: home.join(".kimi-code").join("mcp.json"),
                managed: true,
            }),
            note: "SKILL.md + mcp.json",
        },
        IntegrationSpec {
            target: AgentTarget::Grok,
            display_name: "Grok CLI",
            detect_dirs: vec![home.join(".grok")],
            skill_path: Some(
                home.join(".grok")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: None,
            note: "SKILL.md only",
        },
        IntegrationSpec {
            target: AgentTarget::OpenCode,
            display_name: "OpenCode",
            detect_dirs: vec![
                home.join(".opencode"),
                home.join(".config").join("opencode"),
            ],
            skill_path: Some(
                home.join(".config")
                    .join("opencode")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: Some(McpConfigSpec::JsonFile {
                path: home.join(".opencode").join("mcp_config.json"),
                managed: true,
            }),
            note: "SKILL.md + mcp_config.json",
        },
        IntegrationSpec {
            target: AgentTarget::CcSwitch,
            display_name: "cc-switch",
            detect_dirs: vec![home.join(".cc-switch")],
            skill_path: Some(
                home.join(".cc-switch")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: None,
            note: "Shared SKILL.md",
        },
        IntegrationSpec {
            target: AgentTarget::Cursor,
            display_name: "Cursor IDE",
            detect_dirs: vec![home.join(".cursor")],
            skill_path: None,
            mcp_config: Some(McpConfigSpec::JsonFile {
                path: home.join(".cursor").join("mcp.json"),
                managed: true,
            }),
            note: "MCP stdio (mcp.json)",
        },
        IntegrationSpec {
            target: AgentTarget::Windsurf,
            display_name: "Windsurf",
            detect_dirs: vec![home.join(".codeium").join("windsurf")],
            skill_path: None,
            mcp_config: Some(McpConfigSpec::JsonFile {
                path: home
                    .join(".codeium")
                    .join("windsurf")
                    .join("mcp_config.json"),
                managed: true,
            }),
            note: "MCP stdio (mcp_config.json)",
        },
        IntegrationSpec {
            target: AgentTarget::ClaudeDesktop,
            display_name: "Claude Desktop",
            detect_dirs: vec![claude_desktop_dir],
            skill_path: None,
            mcp_config: Some(McpConfigSpec::JsonFile {
                path: claude_desktop_cfg,
                managed: true,
            }),
            note: "MCP stdio (claude_desktop_config.json)",
        },
        IntegrationSpec {
            target: AgentTarget::Antigravity,
            display_name: "Antigravity",
            detect_dirs: vec![home.join(".gemini")],
            skill_path: Some(
                home.join(".gemini")
                    .join("config")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: None,
            note: "SKILL.md only",
        },
        IntegrationSpec {
            target: AgentTarget::OpenClaw,
            display_name: "OpenClaw / Generic",
            detect_dirs: vec![home.join(".agents")],
            skill_path: Some(
                home.join(".agents")
                    .join("skills")
                    .join("droiddom")
                    .join("SKILL.md"),
            ),
            mcp_config: None,
            note: "Universal SKILL.md",
        },
    ]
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
        vec!["mcp", "--headless"]
    }
}

fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn mcp_json_has_droiddom(path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    if raw.trim().is_empty() {
        return Ok(false);
    }
    let val: Value = serde_json::from_str(&raw).map_err(|e| format!("invalid JSON: {}", e))?;
    let Some(obj) = val.as_object() else {
        return Err("root is not a JSON object".into());
    };
    let Some(servers) = obj.get("mcpServers") else {
        return Ok(false);
    };
    let Some(srv_map) = servers.as_object() else {
        return Err(format!(
            "`mcpServers` is {} (expected object)",
            json_type_name(servers)
        ));
    };
    Ok(srv_map
        .get("droiddom")
        .and_then(|v| v.as_object())
        .is_some())
}

fn codex_toml_has_droiddom(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    raw.lines()
        .any(|line| line.trim() == "[mcp_servers.droiddom]")
}

pub fn print_connect_status() -> Result<(), String> {
    let home = home_dir()?;
    let bin = current_binary_path();
    let specs = build_integration_table(&home);

    println!(
        "╔════════════════════════════════════════════════════════════════════════════════════════╗"
    );
    println!(
        "║  DroidDOM Multi-Agent Integration Radar                                                ║"
    );
    println!(
        "╠════════════════════════════════════════════════════════════════════════════════════════╣"
    );
    println!("║  Binary : {}", bin);
    println!(
        "╚════════════════════════════════════════════════════════════════════════════════════════╝"
    );
    println!();
    println!(
        "| {:<18} | {:<9} | {:<10} | {:<15} | {:<32} |",
        "AI Agent", "Installed", "SKILL.md", "MCP Config", "Notes"
    );
    println!(
        "|--------------------|-----------|------------|-----------------|----------------------------------|"
    );

    for spec in specs {
        let installed = spec.detect_dirs.iter().any(|d| d.exists());
        let skill_status = match &spec.skill_path {
            Some(p) if p.exists() => "READY ✓",
            Some(_) => "Not wired",
            None => "n/a",
        };
        let mcp_status = match &spec.mcp_config {
            Some(McpConfigSpec::JsonFile { path, managed }) => match mcp_json_has_droiddom(path) {
                Ok(true) => "READY ✓",
                Ok(false) => {
                    if *managed {
                        "Not wired"
                    } else {
                        "Manual CLI"
                    }
                }
                Err(_) => "INVALID JSON!",
            },
            Some(McpConfigSpec::CodexToml { path }) => {
                if codex_toml_has_droiddom(path) {
                    "READY ✓"
                } else {
                    "Not wired"
                }
            }
            None => "n/a",
        };
        println!(
            "| {:<18} | {:<9} | {:<10} | {:<15} | {:<32} |",
            spec.display_name,
            if installed { "YES" } else { "-" },
            skill_status,
            mcp_status,
            spec.note
        );
    }
    println!();
    println!(
        "Tip: Run `droiddom --visual connect all` (or `--headless`) to wire every installed AI agent."
    );
    Ok(())
}

pub fn print_connect_snippets(visual: bool) {
    let bin = current_binary_path();
    let args = mcp_args(visual);
    let args_json =
        serde_json::to_string(&args).unwrap_or_else(|_| "[\"mcp\",\"--headless\"]".into());
    let flag_tail = if visual { " --visual" } else { " --headless" };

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
    atomic_write_file(skill_md_path, customized.as_bytes())?;
    Ok(format!("Installed SKILL.md -> {}", skill_md_path.display()))
}

fn preserve_original_backup(path: &Path, suffix_ext: &str, raw: &str) {
    let bak = path.with_extension(suffix_ext);
    if !bak.exists() {
        let _ = fs::write(&bak, raw);
    }
}

fn upsert_mcp_json_file(json_path: &Path, visual: bool, dry_run: bool) -> Result<String, String> {
    let bin = current_binary_path();
    let args = mcp_args(visual);

    let (mut root, existing_raw): (Value, Option<String>) = if json_path.exists() {
        let raw = fs::read_to_string(json_path).map_err(|e| e.to_string())?;
        let parsed = if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).map_err(|e| {
                format!(
                    "Refusing to overwrite malformed JSON {}: {}",
                    json_path.display(),
                    e
                )
            })?
        };
        (parsed, Some(raw))
    } else {
        (json!({}), None)
    };

    if !root.is_object() {
        return Err(format!(
            "Expected JSON object root in {} (found {})",
            json_path.display(),
            json_type_name(&root)
        ));
    }

    {
        let obj = root.as_object_mut().unwrap();
        let servers = obj.entry("mcpServers").or_insert_with(|| json!({}));
        let Some(srv_map) = servers.as_object_mut() else {
            return Err(format!(
                "Expected `mcpServers` to be a JSON object in {} (found {}); refusing to overwrite",
                json_path.display(),
                json_type_name(servers)
            ));
        };
        srv_map.insert(
            "droiddom".to_string(),
            json!({
                "command": bin,
                "args": args
            }),
        );
    }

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
    if let Some(raw) = existing_raw {
        preserve_original_backup(json_path, "json.droiddom.bak", &raw);
    }

    let formatted = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    atomic_write_file(json_path, formatted.as_bytes())?;
    Ok(format!(
        "Wired mcpServers.droiddom ({:?}) -> {}",
        args,
        json_path.display()
    ))
}

fn upsert_codex_toml(toml_path: &Path, visual: bool, dry_run: bool) -> Result<String, String> {
    let bin = current_binary_path();
    let args = mcp_args(visual);
    let args_str =
        serde_json::to_string(&args).unwrap_or_else(|_| "[\"mcp\",\"--headless\"]".into());
    let new_section = format!(
        "[mcp_servers.droiddom]\ncommand = \"{}\"\nargs = {}\n",
        bin, args_str
    );

    if dry_run {
        return Ok(format!(
            "[DRY-RUN] Would upsert [mcp_servers.droiddom] ({:?}) in {}",
            args,
            toml_path.display()
        ));
    }
    if !toml_path.exists() {
        if let Some(parent) = toml_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        atomic_write_file(toml_path, new_section.as_bytes())?;
        return Ok(format!(
            "Created [mcp_servers.droiddom] ({:?}) -> {}",
            args,
            toml_path.display()
        ));
    }

    let raw = fs::read_to_string(toml_path).map_err(|e| e.to_string())?;
    preserve_original_backup(toml_path, "toml.droiddom.bak", &raw);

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

    atomic_write_file(toml_path, updated.as_bytes())?;
    Ok(format!(
        "Wired [mcp_servers.droiddom] ({:?}) -> {}",
        args,
        toml_path.display()
    ))
}

fn apply_integration_spec(
    spec: &IntegrationSpec,
    is_all: bool,
    visual: bool,
    dry_run: bool,
) -> Option<ConnectOutcome> {
    if is_all
        && spec.target != AgentTarget::OpenClaw
        && !spec.detect_dirs.iter().any(|d| d.exists())
    {
        return None;
    }

    let mut messages = Vec::new();
    let mut errors = Vec::new();

    if let Some(skill_path) = &spec.skill_path {
        let should_write = if is_all && spec.target == AgentTarget::OpenCode {
            skill_path
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
                .map(|p| p.exists())
                .unwrap_or(false)
        } else {
            true
        };
        if should_write {
            match write_skill_file(skill_path, dry_run) {
                Ok(msg) => messages.push(msg),
                Err(e) => errors.push(e),
            }
        }
    }

    match &spec.mcp_config {
        Some(McpConfigSpec::JsonFile {
            path,
            managed: true,
        }) => {
            let should_write = if is_all && spec.target == AgentTarget::OpenCode {
                path.parent().map(|p| p.exists()).unwrap_or(false)
            } else {
                true
            };
            if should_write {
                match upsert_mcp_json_file(path, visual, dry_run) {
                    Ok(msg) => messages.push(msg),
                    Err(e) => errors.push(e),
                }
            }
        }
        Some(McpConfigSpec::JsonFile { managed: false, .. }) => {
            let flag = if visual { "--visual" } else { "--headless" };
            messages.push(format!(
                "Manual: Claude Code MCP is managed via CLI (`claude mcp add --scope user droiddom -- droiddom mcp {}`)",
                flag
            ));
        }
        Some(McpConfigSpec::CodexToml { path }) => match upsert_codex_toml(path, visual, dry_run) {
            Ok(msg) => messages.push(msg),
            Err(e) => errors.push(e),
        },
        None => {}
    }

    Some(ConnectOutcome {
        target: spec.display_name,
        ok: errors.is_empty(),
        messages,
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        },
    })
}

pub fn format_connect_message_line(target: &str, msg: &str) -> String {
    let trimmed = msg.trim_start();
    let is_manual_hint = trimmed.starts_with("Manual:") || trimmed.starts_with("Note:");
    let marker = if is_manual_hint { "ℹ" } else { "✓" };
    format!("[DroidDOM Connect] {} [{}] {}", marker, target, msg)
}

pub fn connect_agent_detailed(
    target: AgentTarget,
    visual: bool,
    dry_run: bool,
) -> Result<Vec<ConnectOutcome>, String> {
    let home = home_dir()?;
    let specs = build_integration_table(&home);
    let is_all = target == AgentTarget::All;
    let mut outcomes = Vec::new();

    for spec in &specs {
        if !is_all && spec.target != target {
            continue;
        }
        if let Some(outcome) = apply_integration_spec(spec, is_all, visual, dry_run) {
            outcomes.push(outcome);
        }
    }

    Ok(outcomes)
}

#[allow(dead_code)]
pub fn connect_agent(
    target: AgentTarget,
    visual: bool,
    dry_run: bool,
) -> Result<Vec<String>, String> {
    let outcomes = connect_agent_detailed(target, visual, dry_run)?;
    let mut lines = Vec::new();
    let mut failures = Vec::new();

    for o in outcomes {
        for m in o.messages {
            lines.push(format!("[{}] {}", o.target, m));
        }
        if let Some(err) = o.error {
            failures.push(format!("[{}] {}", o.target, err));
        }
    }

    if !failures.is_empty() {
        let mut msg = String::new();
        if !lines.is_empty() {
            msg.push_str("Completed actions:\n  ");
            msg.push_str(&lines.join("\n  "));
            msg.push('\n');
        }
        msg.push_str("Failed targets:\n  ");
        msg.push_str(&failures.join("\n  "));
        return Err(msg);
    }

    Ok(lines)
}

pub fn validate_package_name(pkg: &str) -> Result<(), String> {
    if pkg.is_empty() || pkg.len() > 255 {
        return Err(format!("Invalid Android package name '{}'", pkg));
    }
    let parts: Vec<&str> = pkg.split('.').collect();
    if parts.len() < 2 {
        return Err(format!(
            "Invalid Android package name '{}': expected dot-separated package (e.g. com.example.app)",
            pkg
        ));
    }
    for seg in parts {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(format!(
                "Invalid Android package name '{}': contains disallowed characters",
                pkg
            ));
        }
    }
    Ok(())
}

pub fn validate_component_name(comp: &str) -> Result<(), String> {
    let Some((pkg, cls)) = comp.split_once('/') else {
        return Err(format!(
            "Invalid Android component '{}': expected <package>/<activity>",
            comp
        ));
    };
    if cls.contains('/') || cls.is_empty() || cls.len() > 255 {
        return Err(format!("Invalid Android component class in '{}'", comp));
    }
    validate_package_name(pkg)?;
    let class_body = cls.strip_prefix('.').unwrap_or(cls);
    if class_body.is_empty() {
        return Err(format!("Empty activity class in component '{}'", comp));
    }
    for seg in class_body.split('.') {
        if seg.is_empty()
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
        {
            return Err(format!(
                "Invalid Android component '{}': disallowed characters in activity class",
                comp
            ));
        }
    }
    Ok(())
}

fn shell_single_quote(s: &str) -> Result<String, String> {
    if s.contains('\0') {
        return Err("Argument contains NUL byte".into());
    }
    Ok(format!("'{}'", s.replace('\'', "'\\''")))
}

pub fn check_am_start_output(out: &str) -> Result<String, String> {
    for line in out.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("error:")
            || lower.starts_with("error type")
            || lower.contains("securityexception")
            || lower.contains("activitynotfoundexception")
            || lower.contains("illegalargumentexception")
            || lower.contains("permission denial")
            || lower.contains("unable to resolve intent")
            || (lower.contains("activity class") && lower.contains("does not exist"))
            || lower.contains("exception occurred while executing")
        {
            return Err(format!("am start failed: {}", out.trim()));
        }
    }
    Ok(out.trim().to_string())
}

fn check_monkey_output(out: &str) -> Result<String, String> {
    let lower = out.to_ascii_lowercase();
    if lower.contains("no activities found to run")
        || lower.contains("monkey aborted")
        || lower.contains("error:")
    {
        return Err(format!("monkey launch failed: {}", out.trim()));
    }
    Ok(out.trim().to_string())
}

/// Launch any Android app package, Settings screen alias, explicit Activity component, or URI deep-link.
pub fn open_target_on_device(serial: &str, raw_target: &str) -> Result<String, String> {
    validate_serial(serial)?;
    let target = raw_target.trim();
    if target.is_empty() {
        return Err("Target cannot be empty (pass a URL, settings alias, or package name)".into());
    }
    if target.contains('\0') || target.contains('\r') || target.contains('\n') {
        return Err("Target cannot contain control characters or newlines".into());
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
        let out = run_adb_shell(serial, &format!("am start -a {}", intent_action))?;
        return check_am_start_output(&out);
    }

    if target.contains("://") || lower.starts_with("tel:") || lower.starts_with("mailto:") {
        let quoted_uri = shell_single_quote(target)?;
        // For http/https web URLs, prefer browsers built on standard Chromium / System WebView
        // (Chrome, Edge, Brave, Via, Firefox, Samsung Internet) that expose full AXTree @ref + href DOM,
        // avoiding OEM custom kernels (e.g. ColorOS com.heytap.browser McWebViewCore) that strip WebView DOM!
        if (lower.starts_with("http://") || lower.starts_with("https://"))
            && let Some(browser_pkg) = pick_semantic_web_browser(serial)
        {
            validate_package_name(&browser_pkg)?;
            let quoted_pkg = shell_single_quote(&browser_pkg)?;
            let out = run_adb_shell(
                serial,
                &format!(
                    "am start -p {} -a android.intent.action.VIEW -d {}",
                    quoted_pkg, quoted_uri
                ),
            )?;
            let ok_out = check_am_start_output(&out)?;
            return Ok(format!(
                "Opened URL in {} (AXTree WebView DOM ready): {}",
                browser_pkg,
                ok_out.lines().next().unwrap_or("OK")
            ));
        }
        let out = run_adb_shell(
            serial,
            &format!("am start -a android.intent.action.VIEW -d {}", quoted_uri),
        )?;
        return check_am_start_output(&out);
    }

    if target.contains('/') {
        validate_component_name(target)?;
        let quoted_comp = shell_single_quote(target)?;
        let out = run_adb_shell(serial, &format!("am start -n {}", quoted_comp))?;
        return check_am_start_output(&out);
    }

    let pkg = if target.contains('.') {
        validate_package_name(target)?;
        target.to_string()
    } else {
        let resolved_pkg = resolve_package_keyword(serial, &lower)?;
        validate_package_name(&resolved_pkg)?;
        resolved_pkg
    };

    let quoted_pkg = shell_single_quote(&pkg)?;
    let resolved = run_adb_shell(
        serial,
        &format!("cmd package resolve-activity --brief {}", quoted_pkg),
    )
    .unwrap_or_default();
    let comp = resolved.lines().last().map(|l| l.trim()).unwrap_or("");
    if !comp.is_empty() && !comp.starts_with("No activity") && validate_component_name(comp).is_ok()
    {
        let quoted_comp = shell_single_quote(comp)?;
        let out = run_adb_shell(serial, &format!("am start -n {}", quoted_comp))?;
        let ok_out = check_am_start_output(&out)?;
        return Ok(format!(
            "Launched {} ({})",
            pkg,
            ok_out.lines().next().unwrap_or("OK")
        ));
    }

    let out = run_adb_shell(
        serial,
        &format!(
            "monkey -p {} -c android.intent.category.LAUNCHER 1",
            quoted_pkg
        ),
    )?;
    let ok_out = check_monkey_output(&out)?;
    Ok(format!(
        "Launched {} ({})",
        pkg,
        ok_out.lines().last().unwrap_or("OK")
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
    adb_ops::run_adb_timeout(&["-s", serial, "shell", shell_cmd], 10_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = env::temp_dir().join(format!(
            "droiddom_connect_test_{}_{}_{}",
            tag,
            std::process::id(),
            nonce
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn test_validate_package_name() {
        assert!(validate_package_name("com.android.chrome").is_ok());
        assert!(validate_package_name("com.foo_bar.app2").is_ok());
        assert!(validate_package_name("chrome").is_err());
        assert!(validate_package_name("").is_err());
        assert!(validate_package_name("a.b';reboot;'").is_err());
        assert!(validate_package_name("-a.b").is_err());
        assert!(validate_package_name("com..chrome").is_err());
        assert!(validate_package_name("com.foo/bar").is_err());
        assert!(validate_package_name("com.foo bar").is_err());
    }

    #[test]
    fn test_validate_component_name() {
        assert!(validate_component_name("com.android.settings/.Settings").is_ok());
        assert!(
            validate_component_name("com.android.chrome/com.google.android.apps.chrome.Main")
                .is_ok()
        );
        assert!(validate_component_name("com.example.app/.Main$Inner").is_ok());
        assert!(validate_component_name("com.example.app/").is_err());
        assert!(validate_component_name("com.example.app/.").is_err());
        assert!(validate_component_name("badpkg/.Main").is_err());
        assert!(validate_component_name("com.example.app/.Main;id").is_err());
        assert!(validate_component_name("com.example.app/.Main'").is_err());
        assert!(validate_component_name("com.example.app/a/b").is_err());
    }

    #[test]
    fn test_check_am_start_output() {
        assert!(
            check_am_start_output(
                "Starting: Intent { act=android.intent.action.MAIN cmp=com.android.settings/.Settings }"
            )
            .is_ok()
        );
        assert!(
            check_am_start_output(
                "Starting: Intent { cmp=com.foo/.Bar }\nError type 3\nError: Activity class {com.foo/com.foo.Bar} does not exist."
            )
            .is_err()
        );
        assert!(
            check_am_start_output(
                "java.lang.SecurityException: Permission Denial: starting Intent"
            )
            .is_err()
        );
        assert!(
            check_am_start_output(
                "Error: Activity not started, unable to resolve Intent { act=android.intent.action.VIEW }"
            )
            .is_err()
        );
    }

    #[test]
    fn test_upsert_mcp_json_preserves_original_backup_and_validates_shape() {
        let dir = temp_test_dir("json");
        let cfg = dir.join("mcp.json");
        let bak = cfg.with_extension("json.droiddom.bak");

        // 1. Reject array `mcpServers`
        fs::write(&cfg, r#"{"mcpServers": ["not-an-object"]}"#).unwrap();
        let err = upsert_mcp_json_file(&cfg, false, false).unwrap_err();
        assert!(err.contains("Expected `mcpServers` to be a JSON object"));
        assert!(!bak.exists());

        // 2. Valid initial config -> writes headless args and saves original backup
        let original = r#"{"mcpServers": {"other": {"command": "foo"}}}"#;
        fs::write(&cfg, original).unwrap();
        upsert_mcp_json_file(&cfg, false, false).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        assert!(mcp_json_has_droiddom(&cfg).unwrap());

        let parsed: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(
            parsed["mcpServers"]["droiddom"]["args"],
            json!(["mcp", "--headless"])
        );

        // 3. Second run updates config to visual, but MUST NOT overwrite original .bak!
        upsert_mcp_json_file(&cfg, true, false).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        let parsed2: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(
            parsed2["mcpServers"]["droiddom"]["args"],
            json!(["mcp", "--visual"])
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_codex_toml_backup_and_detection() {
        let dir = temp_test_dir("toml");
        let cfg = dir.join("config.toml");
        let bak = cfg.with_extension("toml.droiddom.bak");

        let original = "model = \"gpt-5\"\n";
        fs::write(&cfg, original).unwrap();
        assert!(!codex_toml_has_droiddom(&cfg));

        upsert_codex_toml(&cfg, false, false).unwrap();
        assert!(codex_toml_has_droiddom(&cfg));
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        let first = fs::read_to_string(&cfg).unwrap();
        assert!(first.contains("[\"mcp\",\"--headless\"]"));

        upsert_codex_toml(&cfg, true, false).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        let second = fs::read_to_string(&cfg).unwrap();
        assert!(second.contains("[\"mcp\",\"--visual\"]"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_format_connect_message_line_uses_neutral_marker_for_manual_hint() {
        let manual = format_connect_message_line(
            "Claude Code",
            "Manual: Claude Code MCP is managed via CLI (`claude mcp add --scope user droiddom -- droiddom mcp --headless`)",
        );
        assert!(manual.contains("ℹ"));
        assert!(!manual.contains("✓"));

        let wired = format_connect_message_line(
            "Claude Code",
            "Installed SKILL.md -> /home/user/.claude/skills/droiddom/SKILL.md",
        );
        assert!(wired.contains("✓"));
    }
}
