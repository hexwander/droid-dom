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

#[derive(Debug, Clone, PartialEq, Eq)]
enum McpConfigHealth {
    Ready,
    NotWired,
    ManualCli,
    Incomplete(String),
    MissingBinary(String),
    InvalidFormat(String),
}

fn escape_toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c == '\u{7F}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn resolve_command_on_path(cmd_name: &str) -> Option<PathBuf> {
    let trimmed = cmd_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_os = env::var_os("PATH")?;
    #[cfg(target_os = "windows")]
    let exts: Vec<String> = {
        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string());
        let mut list: Vec<String> = pathext
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .collect();
        if !list.iter().any(|e| e == ".exe") {
            list.insert(0, ".exe".to_string());
        }
        list
    };
    for dir in env::split_paths(&path_os) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(trimmed);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(target_os = "windows")]
        {
            let p = Path::new(trimmed);
            if p.extension().is_none() {
                for ext in &exts {
                    let with_ext = dir.join(format!("{}{}", trimmed, ext));
                    if with_ext.is_file() {
                        return Some(with_ext);
                    }
                }
            }
        }
    }
    None
}

fn command_binary_exists(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let p = Path::new(trimmed);
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.starts_with('.') {
        return p.is_file();
    }
    resolve_command_on_path(trimmed).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TomlStringState {
    Normal,
    MultilineBasic,
    MultilineLiteral,
}

#[derive(Debug, Clone)]
struct TomlKeySpan {
    key: String,
    segments: Vec<String>,
    start_line: usize,
    end_line: usize,
    value_raw: String,
}

#[derive(Debug, Clone)]
struct TomlSection {
    segments: Vec<String>,
    header_line: usize,
    end_line: usize, // exclusive
    is_array_table: bool,
}

#[derive(Debug, Clone)]
enum TomlParsedValue {
    Str(String),
    Array(Vec<TomlParsedValue>),
    InlineTable(Vec<(Vec<String>, TomlParsedValue)>),
    Scalar,
}

/// Advance TOML multiline string / bracket state over one line and return the line text
/// up to any top-level `#` comment (outside strings).
fn scan_toml_line(
    line: &str,
    str_state: &mut TomlStringState,
    bracket_depth: &mut i32,
) -> Result<String, String> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut code_end = len;
    let mut in_single_basic = false;
    let mut in_single_literal = false;

    while i < len {
        match *str_state {
            TomlStringState::MultilineBasic => {
                if bytes[i] == b'\\' {
                    if i + 1 < len {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    let mut q = 1usize;
                    while i + q < len && bytes[i + q] == b'"' {
                        q += 1;
                    }
                    if q >= 6 {
                        return Err(
                            "invalid 6+ consecutive quotes in TOML multiline basic string".into(),
                        );
                    }
                    if q >= 3 {
                        *str_state = TomlStringState::Normal;
                    }
                    i += q;
                    continue;
                }
                i += 1;
            }
            TomlStringState::MultilineLiteral => {
                if bytes[i] == b'\'' {
                    let mut q = 1usize;
                    while i + q < len && bytes[i + q] == b'\'' {
                        q += 1;
                    }
                    if q >= 6 {
                        return Err(
                            "invalid 6+ consecutive quotes in TOML multiline literal string".into(),
                        );
                    }
                    if q >= 3 {
                        *str_state = TomlStringState::Normal;
                    }
                    i += q;
                    continue;
                }
                i += 1;
            }
            TomlStringState::Normal => {
                if in_single_basic {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        in_single_basic = false;
                    }
                    i += 1;
                } else if in_single_literal {
                    if bytes[i] == b'\'' {
                        in_single_literal = false;
                    }
                    i += 1;
                } else {
                    if bytes[i] == b'#' {
                        code_end = i;
                        break;
                    }
                    if i + 2 < len && &bytes[i..i + 3] == b"\"\"\"" {
                        *str_state = TomlStringState::MultilineBasic;
                        i += 3;
                        continue;
                    }
                    if i + 2 < len && &bytes[i..i + 3] == b"'''" {
                        *str_state = TomlStringState::MultilineLiteral;
                        i += 3;
                        continue;
                    }
                    match bytes[i] {
                        b'"' => in_single_basic = true,
                        b'\'' => in_single_literal = true,
                        b'[' | b'{' => *bracket_depth += 1,
                        b']' | b'}' => *bracket_depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
        }
    }

    if in_single_basic || in_single_literal {
        return Err("unterminated single-line string in TOML".into());
    }
    Ok(line[..code_end].to_string())
}

fn unescape_toml_basic_string_ex(inner: &str, multiline: bool) -> Result<String, String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        if multiline && matches!(chars.peek(), Some(' ' | '\t' | '\r' | '\n')) {
            let mut saw_newline = false;
            while let Some(&ws) = chars.peek() {
                if matches!(ws, ' ' | '\t') {
                    chars.next();
                } else if matches!(ws, '\r' | '\n') {
                    saw_newline = true;
                    chars.next();
                } else {
                    break;
                }
            }
            if !saw_newline {
                return Err("invalid line-ending backslash escape in TOML multiline string".into());
            }
            continue;
        }
        let Some(esc) = chars.next() else {
            return Err("dangling escape in TOML string".into());
        };
        match esc {
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{08}'),
            'f' => out.push('\u{0C}'),
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                if hex.len() != 4 {
                    return Err("invalid \\uXXXX escape in TOML string".into());
                }
                let cp = u32::from_str_radix(&hex, 16)
                    .map_err(|_| "invalid hex in \\uXXXX escape".to_string())?;
                let c = char::from_u32(cp)
                    .ok_or_else(|| "invalid Unicode scalar in \\uXXXX escape".to_string())?;
                out.push(c);
            }
            'U' => {
                let hex: String = chars.by_ref().take(8).collect();
                if hex.len() != 8 {
                    return Err("invalid \\UXXXXXXXX escape in TOML string".into());
                }
                let cp = u32::from_str_radix(&hex, 16)
                    .map_err(|_| "invalid hex in \\UXXXXXXXX escape".to_string())?;
                let c = char::from_u32(cp)
                    .ok_or_else(|| "invalid Unicode scalar in \\UXXXXXXXX escape".to_string())?;
                out.push(c);
            }
            other => {
                return Err(format!("unsupported TOML escape \\{}", other));
            }
        }
    }
    Ok(out)
}

fn unescape_toml_basic_string(inner: &str) -> Result<String, String> {
    unescape_toml_basic_string_ex(inner, false)
}

struct TomlValueCursor<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> TomlValueCursor<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_inline_ws(&mut self) {
        while let Some(b' ' | b'\t') = self.peek() {
            self.pos += 1;
        }
    }

    fn skip_ws_and_comments(&mut self) {
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                b'#' => {
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == b'\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        let len = self.bytes.len();
        if self.pos + 3 <= len && &self.bytes[self.pos..self.pos + 3] == b"\"\"\"" {
            self.pos += 3;
            let content_start = if self.pos < len && self.bytes[self.pos] == b'\n' {
                self.pos += 1;
                self.pos
            } else if self.pos + 1 < len && &self.bytes[self.pos..self.pos + 2] == b"\r\n" {
                self.pos += 2;
                self.pos
            } else {
                self.pos
            };
            while self.pos < len {
                if self.bytes[self.pos] == b'\\' {
                    if self.pos + 1 >= len {
                        return Err("dangling escape in TOML multiline basic string".into());
                    }
                    self.pos += 2;
                    continue;
                }
                if self.bytes[self.pos] == b'"' {
                    let run_start = self.pos;
                    let mut q = 1usize;
                    while self.pos + q < len && self.bytes[self.pos + q] == b'"' {
                        q += 1;
                    }
                    if q >= 6 {
                        return Err(
                            "invalid 6+ consecutive quotes in TOML multiline basic string".into(),
                        );
                    }
                    if q >= 3 {
                        let content_end = run_start + (q - 3);
                        self.pos += q;
                        return unescape_toml_basic_string_ex(
                            &self.src[content_start..content_end],
                            true,
                        );
                    }
                    self.pos += q;
                    continue;
                }
                self.pos += 1;
            }
            return Err("unterminated multiline basic string in TOML".into());
        }

        if self.pos + 3 <= len && &self.bytes[self.pos..self.pos + 3] == b"'''" {
            self.pos += 3;
            let content_start = if self.pos < len && self.bytes[self.pos] == b'\n' {
                self.pos += 1;
                self.pos
            } else if self.pos + 1 < len && &self.bytes[self.pos..self.pos + 2] == b"\r\n" {
                self.pos += 2;
                self.pos
            } else {
                self.pos
            };
            while self.pos < len {
                if self.bytes[self.pos] == b'\'' {
                    let run_start = self.pos;
                    let mut q = 1usize;
                    while self.pos + q < len && self.bytes[self.pos + q] == b'\'' {
                        q += 1;
                    }
                    if q >= 6 {
                        return Err(
                            "invalid 6+ consecutive quotes in TOML multiline literal string".into(),
                        );
                    }
                    if q >= 3 {
                        let content_end = run_start + (q - 3);
                        self.pos += q;
                        return Ok(self.src[content_start..content_end].to_string());
                    }
                    self.pos += q;
                    continue;
                }
                self.pos += 1;
            }
            return Err("unterminated multiline literal string in TOML".into());
        }

        match self.peek() {
            Some(b'"') => {
                self.pos += 1;
                let start = self.pos;
                while self.pos < len {
                    match self.bytes[self.pos] {
                        b'\\' => {
                            if self.pos + 1 >= len {
                                return Err("unterminated escape in TOML string".into());
                            }
                            self.pos += 2;
                        }
                        b'"' => {
                            let end = self.pos;
                            self.pos += 1;
                            return unescape_toml_basic_string(&self.src[start..end]);
                        }
                        b'\r' | b'\n' => {
                            return Err("newline inside single-line TOML string".into());
                        }
                        _ => self.pos += 1,
                    }
                }
                Err("unterminated basic string in TOML".into())
            }
            Some(b'\'') => {
                self.pos += 1;
                let start = self.pos;
                while self.pos < len {
                    match self.bytes[self.pos] {
                        b'\'' => {
                            let end = self.pos;
                            self.pos += 1;
                            return Ok(self.src[start..end].to_string());
                        }
                        b'\r' | b'\n' => {
                            return Err("newline inside single-line TOML literal string".into());
                        }
                        _ => self.pos += 1,
                    }
                }
                Err("unterminated literal string in TOML".into())
            }
            _ => Err("expected TOML string literal".into()),
        }
    }

    fn parse_array(&mut self) -> Result<Vec<TomlParsedValue>, String> {
        if self.peek() != Some(b'[') {
            return Err("expected TOML array `[...]`".into());
        }
        self.pos += 1;
        self.skip_ws_and_comments();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Vec::new());
        }
        if self.peek() == Some(b',') {
            return Err("unexpected leading comma in TOML array".into());
        }
        let mut items = Vec::new();
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws_and_comments();
            match self.peek() {
                Some(b']') => {
                    self.pos += 1;
                    return Ok(items);
                }
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws_and_comments();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return Ok(items);
                    }
                    if self.peek() == Some(b',') {
                        return Err("duplicate comma in TOML array".into());
                    }
                }
                Some(_) => {
                    return Err("missing comma between elements in TOML array".into());
                }
                None => {
                    return Err("unterminated TOML array".into());
                }
            }
        }
    }

    fn parse_inline_key(&mut self) -> Result<Vec<String>, String> {
        let mut segs = Vec::new();
        loop {
            self.skip_inline_ws();
            match self.peek() {
                Some(b'"' | b'\'') => {
                    if self.pos + 3 <= self.bytes.len()
                        && (&self.bytes[self.pos..self.pos + 3] == b"\"\"\""
                            || &self.bytes[self.pos..self.pos + 3] == b"'''")
                    {
                        return Err("multiline strings are not allowed as TOML keys".into());
                    }
                    segs.push(self.parse_string()?);
                }
                Some(b) if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' => {
                    let start = self.pos;
                    while let Some(c) = self.peek() {
                        if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    segs.push(self.src[start..self.pos].to_string());
                }
                _ => return Err("invalid key inside TOML inline table".into()),
            }
            self.skip_inline_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
                continue;
            }
            break;
        }
        Ok(segs)
    }

    fn parse_inline_table(&mut self) -> Result<Vec<(Vec<String>, TomlParsedValue)>, String> {
        if self.peek() != Some(b'{') {
            return Err("expected TOML inline table `{...}`".into());
        }
        self.pos += 1;
        self.skip_inline_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Vec::new());
        }
        if self.peek() == Some(b',') {
            return Err("unexpected leading comma in TOML inline table".into());
        }
        let mut entries = Vec::new();
        loop {
            if matches!(self.peek(), Some(b'\r' | b'\n')) {
                return Err("newlines are not allowed inside TOML v1.0 inline tables".into());
            }
            let key_segs = self.parse_inline_key()?;
            self.skip_inline_ws();
            if self.peek() != Some(b'=') {
                return Err("expected `=` after key in TOML inline table".into());
            }
            self.pos += 1;
            self.skip_inline_ws();
            let val = self.parse_value()?;
            entries.push((key_segs, val));
            self.skip_inline_ws();
            match self.peek() {
                Some(b'}') => {
                    self.pos += 1;
                    validate_inline_table_keys(&entries)?;
                    return Ok(entries);
                }
                Some(b',') => {
                    self.pos += 1;
                    self.skip_inline_ws();
                    if self.peek() == Some(b'}') {
                        return Err(
                            "trailing comma is not permitted in TOML v1.0 inline tables".into()
                        );
                    }
                    if self.peek() == Some(b',') {
                        return Err("duplicate comma in TOML inline table".into());
                    }
                }
                Some(_) => {
                    return Err("missing comma between fields in TOML inline table".into());
                }
                None => {
                    return Err("unterminated TOML inline table".into());
                }
            }
        }
    }

    fn parse_scalar(&mut self) -> Result<TomlParsedValue, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b'#') {
                break;
            }
            self.pos += 1;
        }
        let first_tok = &self.src[start..self.pos];
        if first_tok.is_empty() {
            return Err("missing value in TOML assignment".into());
        }
        if first_tok == "true" || first_tok == "false" {
            return Ok(TomlParsedValue::Scalar);
        }
        if is_valid_toml_number(first_tok) {
            return Ok(TomlParsedValue::Scalar);
        }
        if is_valid_toml_date_or_time_prefix(first_tok) {
            // Allow space-separated TOML local/offset datetime: `YYYY-MM-DD HH:MM:SS...`
            let saved = self.pos;
            if self.peek() == Some(b' ') && first_tok.len() == 10 && first_tok.as_bytes()[4] == b'-'
            {
                self.pos += 1;
                let t_start = self.pos;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    while let Some(b) = self.peek() {
                        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b'#') {
                            break;
                        }
                        self.pos += 1;
                    }
                    let second_tok = &self.src[t_start..self.pos];
                    if is_valid_toml_date_or_time_prefix(second_tok) {
                        return Ok(TomlParsedValue::Scalar);
                    }
                }
                self.pos = saved;
            }
            return Ok(TomlParsedValue::Scalar);
        }
        Err(format!("invalid TOML literal `{}`", first_tok))
    }

    fn parse_value(&mut self) -> Result<TomlParsedValue, String> {
        self.skip_ws_and_comments();
        match self.peek() {
            Some(b'"' | b'\'') => Ok(TomlParsedValue::Str(self.parse_string()?)),
            Some(b'[') => Ok(TomlParsedValue::Array(self.parse_array()?)),
            Some(b'{') => Ok(TomlParsedValue::InlineTable(self.parse_inline_table()?)),
            Some(_) => self.parse_scalar(),
            None => Err("unexpected end of TOML value".into()),
        }
    }

    fn parse_complete_value(raw: &'a str) -> Result<TomlParsedValue, String> {
        let mut cur = Self::new(raw);
        let val = cur.parse_value()?;
        cur.skip_ws_and_comments();
        if cur.pos != cur.bytes.len() {
            return Err(format!(
                "unexpected trailing tokens in TOML value `{}`",
                &raw[cur.pos..]
            ));
        }
        Ok(val)
    }
}

fn is_valid_toml_number(tok: &str) -> bool {
    let body = tok.strip_prefix(['+', '-']).unwrap_or(tok);
    if matches!(body, "inf" | "nan") {
        return true;
    }
    if tok.starts_with(['+', '-'])
        && (body.starts_with("0x") || body.starts_with("0o") || body.starts_with("0b"))
    {
        return false;
    }
    if let Some(hex) = body.strip_prefix("0x") {
        return !hex.is_empty()
            && !hex.starts_with('_')
            && !hex.ends_with('_')
            && !hex.contains("__")
            && hex.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_');
    }
    if let Some(oct) = body.strip_prefix("0o") {
        return !oct.is_empty()
            && !oct.starts_with('_')
            && !oct.ends_with('_')
            && !oct.contains("__")
            && oct.bytes().all(|b| matches!(b, b'0'..=b'7' | b'_'));
    }
    if let Some(bin) = body.strip_prefix("0b") {
        return !bin.is_empty()
            && !bin.starts_with('_')
            && !bin.ends_with('_')
            && !bin.contains("__")
            && bin.bytes().all(|b| matches!(b, b'0' | b'1' | b'_'));
    }
    if body.is_empty()
        || body.starts_with('_')
        || body.ends_with('_')
        || body.starts_with('.')
        || body.ends_with('.')
        || body.contains("__")
    {
        return false;
    }
    let clean = body.replace('_', "");
    clean.parse::<i64>().is_ok() || clean.parse::<f64>().is_ok()
}

fn is_valid_toml_date_or_time_prefix(tok: &str) -> bool {
    if tok.len() < 5 {
        return false;
    }
    let has_date_sep = tok.len() >= 10
        && tok.as_bytes()[0..4].iter().all(|b| b.is_ascii_digit())
        && tok.as_bytes()[4] == b'-'
        && tok.as_bytes()[7] == b'-';
    let has_time_sep = tok.len() >= 5
        && tok.as_bytes()[0..2].iter().all(|b| b.is_ascii_digit())
        && tok.as_bytes()[2] == b':';
    if !has_date_sep && !has_time_sep {
        return false;
    }
    tok.bytes().all(|b| {
        b.is_ascii_digit() || matches!(b, b'-' | b':' | b'T' | b't' | b'Z' | b'z' | b'+' | b'.')
    })
}

fn validate_inline_table_keys(entries: &[(Vec<String>, TomlParsedValue)]) -> Result<(), String> {
    use std::collections::BTreeSet;
    let mut leaves: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut subtables: BTreeSet<Vec<String>> = BTreeSet::new();
    for (segs, val) in entries {
        for depth in 1..segs.len() {
            let prefix = segs[..depth].to_vec();
            if leaves.contains(&prefix) {
                return Err(format!(
                    "conflicting key `{}` inside TOML inline table",
                    prefix.join(".")
                ));
            }
            subtables.insert(prefix);
        }
        if leaves.contains(segs) || subtables.contains(segs) {
            return Err(format!(
                "duplicate or conflicting key `{}` inside TOML inline table",
                segs.join(".")
            ));
        }
        leaves.insert(segs.clone());
        if let TomlParsedValue::InlineTable(sub) = val {
            validate_inline_table_keys(sub)?;
        }
    }
    Ok(())
}

fn parse_toml_string_literal(raw: &str) -> Result<String, String> {
    match TomlValueCursor::parse_complete_value(raw.trim())? {
        TomlParsedValue::Str(s) => Ok(s),
        _ => Err(format!(
            "expected TOML string literal, found `{}`",
            raw.trim()
        )),
    }
}

fn parse_toml_string_array(raw: &str) -> Result<Vec<String>, String> {
    match TomlValueCursor::parse_complete_value(raw.trim())? {
        TomlParsedValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    TomlParsedValue::Str(s) => out.push(s),
                    _ => return Err("non-string element in TOML `args` array".into()),
                }
            }
            Ok(out)
        }
        _ => Err("expected TOML array `[...]`".into()),
    }
}

fn parse_toml_dotted_key(raw: &str) -> Result<Vec<String>, String> {
    let mut segments = Vec::new();
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    loop {
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            return Err("empty key segment in TOML header".into());
        }
        if bytes[i] == b'"' {
            let start = i + 1;
            i += 1;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated quoted key in TOML header".into());
            }
            segments.push(unescape_toml_basic_string(&raw[start..i])?);
            i += 1;
        } else if bytes[i] == b'\'' {
            let start = i + 1;
            i += 1;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\'' {
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated literal key in TOML header".into());
            }
            segments.push(raw[start..i].to_string());
            i += 1;
        } else {
            let start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
            {
                i += 1;
            }
            if i == start {
                return Err(format!("invalid key character in TOML header `{}`", raw));
            }
            segments.push(raw[start..i].to_string());
        }
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'.' {
            i += 1;
            continue;
        }
        return Err(format!(
            "unexpected trailing tokens in TOML header `{}`",
            raw
        ));
    }
    Ok(segments)
}

fn parse_toml_header_line(code_line: &str) -> Result<Option<(Vec<String>, bool)>, String> {
    let trimmed = code_line.trim();
    if !trimmed.starts_with('[') {
        return Ok(None);
    }
    if let Some(inner) = trimmed
        .strip_prefix("[[")
        .and_then(|s| s.strip_suffix("]]"))
    {
        return Ok(Some((parse_toml_dotted_key(inner)?, true)));
    }
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Ok(Some((parse_toml_dotted_key(inner)?, false)));
    }
    Err(format!("malformed TOML table header `{}`", trimmed))
}

fn parse_toml_sections(lines: &[&str]) -> Result<Vec<TomlSection>, String> {
    let mut sections: Vec<TomlSection> = Vec::new();
    let mut str_state = TomlStringState::Normal;
    let mut bracket_depth: i32 = 0;

    for (idx, line) in lines.iter().enumerate() {
        let was_top_level = str_state == TomlStringState::Normal && bracket_depth == 0;
        if was_top_level {
            let trimmed_start = line.trim_start();
            if trimmed_start.starts_with('[') {
                // Header line: strip trailing comment outside quotes without changing bracket_depth
                let mut tmp_state = TomlStringState::Normal;
                let mut tmp_depth = 0;
                let code = scan_toml_line(line, &mut tmp_state, &mut tmp_depth)?;
                if tmp_state != TomlStringState::Normal || tmp_depth != 0 {
                    return Err(format!("malformed TOML table header at line {}", idx + 1));
                }
                if let Some((segments, is_array_table)) = parse_toml_header_line(&code)? {
                    if let Some(prev) = sections.last_mut() {
                        prev.end_line = idx;
                    }
                    sections.push(TomlSection {
                        segments,
                        header_line: idx,
                        end_line: lines.len(),
                        is_array_table,
                    });
                    continue;
                }
            }
        }
        let _ = scan_toml_line(line, &mut str_state, &mut bracket_depth)?;
        if bracket_depth < 0 {
            return Err(format!("unexpected closing bracket at line {}", idx + 1));
        }
    }

    if str_state != TomlStringState::Normal {
        return Err("unterminated multiline string in TOML".into());
    }
    if bracket_depth != 0 {
        return Err("unterminated array or inline table in TOML".into());
    }

    Ok(sections)
}

fn split_toml_key_value(code_line: &str) -> Result<(Vec<String>, String), String> {
    let bytes = code_line.as_bytes();
    let mut in_basic = false;
    let mut in_literal = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if in_basic {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_basic = false;
            }
        } else if in_literal {
            if bytes[i] == b'\'' {
                in_literal = false;
            }
        } else {
            if i + 3 <= bytes.len() && (&bytes[i..i + 3] == b"\"\"\"" || &bytes[i..i + 3] == b"'''")
            {
                return Err("multiline strings are not allowed as TOML keys".into());
            }
            match bytes[i] {
                b'"' => in_basic = true,
                b'\'' => in_literal = true,
                b'=' => {
                    let lhs = code_line[..i].trim();
                    let rhs = code_line[i + 1..].trim();
                    let segs = parse_toml_dotted_key(lhs)?;
                    return Ok((segs, rhs.to_string()));
                }
                _ => {}
            }
        }
        i += 1;
    }
    Err(format!(
        "expected `key = value` assignment, found `{}`",
        code_line
    ))
}

fn parse_section_key_spans(
    lines: &[&str],
    body_start: usize,
    body_end: usize,
) -> Result<Vec<TomlKeySpan>, String> {
    let mut spans = Vec::new();
    let mut str_state = TomlStringState::Normal;
    let mut bracket_depth: i32 = 0;
    let mut active: Option<(Vec<String>, usize, String)> = None;

    for (idx, line) in lines.iter().enumerate().take(body_end).skip(body_start) {
        let was_top_level = str_state == TomlStringState::Normal && bracket_depth == 0;
        let code = scan_toml_line(line, &mut str_state, &mut bracket_depth)?;
        if bracket_depth < 0 {
            return Err(format!("unexpected closing bracket at line {}", idx + 1));
        }
        if was_top_level {
            let trimmed = code.trim();
            if !trimmed.is_empty() {
                let (segments, rhs) = split_toml_key_value(trimmed)
                    .map_err(|e| format!("{} at line {}", e, idx + 1))?;
                let key = segments.join(".");
                if str_state == TomlStringState::Normal && bracket_depth == 0 {
                    spans.push(TomlKeySpan {
                        key,
                        segments,
                        start_line: idx,
                        end_line: idx,
                        value_raw: rhs,
                    });
                } else {
                    active = Some((segments, idx, rhs));
                }
            }
        } else if let Some((_, _, ref mut val_acc)) = active {
            val_acc.push('\n');
            val_acc.push_str(&code);
            if str_state == TomlStringState::Normal
                && bracket_depth == 0
                && let Some((segments, start_line, value_raw)) = active.take()
            {
                spans.push(TomlKeySpan {
                    key: segments.join("."),
                    segments,
                    start_line,
                    end_line: idx,
                    value_raw,
                });
            }
        }
    }

    if active.is_some() || str_state != TomlStringState::Normal || bracket_depth != 0 {
        return Err("unterminated value inside TOML section".into());
    }
    Ok(spans)
}

fn register_inline_table_paths(
    base: &[String],
    entries: &[(Vec<String>, TomlParsedValue)],
    sealed_values: &mut std::collections::BTreeSet<Vec<String>>,
    sealed_tables: &mut std::collections::BTreeSet<Vec<String>>,
) -> Result<(), String> {
    sealed_tables.insert(base.to_vec());
    for (rel_segs, val) in entries {
        for depth in 1..rel_segs.len() {
            let mut mid = base.to_vec();
            mid.extend_from_slice(&rel_segs[..depth]);
            sealed_tables.insert(mid);
        }
        let mut full = base.to_vec();
        full.extend_from_slice(rel_segs);
        if let TomlParsedValue::InlineTable(sub) = val {
            register_inline_table_paths(&full, sub, sealed_values, sealed_tables)?;
        } else {
            sealed_values.insert(full);
        }
    }
    Ok(())
}

#[derive(Default)]
struct TomlDocValidator {
    explicit_tables: std::collections::BTreeSet<Vec<String>>,
    implicit_super_tables: std::collections::BTreeSet<Vec<String>>,
    dotted_closed_tables: std::collections::BTreeSet<Vec<String>>,
    sealed_inline_tables: std::collections::BTreeSet<Vec<String>>,
    sealed_values: std::collections::BTreeSet<Vec<String>>,
    array_tables: std::collections::BTreeSet<Vec<String>>,
}

impl TomlDocValidator {
    fn validate_block(
        &mut self,
        lines: &[&str],
        table_prefix: &[String],
        body_start: usize,
        body_end: usize,
    ) -> Result<(), String> {
        use std::collections::BTreeSet;
        let spans = parse_section_key_spans(lines, body_start, body_end)?;
        let mut local_dotted_tables: BTreeSet<Vec<String>> = BTreeSet::new();
        for sp in &spans {
            let parsed_val = TomlValueCursor::parse_complete_value(&sp.value_raw)
                .map_err(|e| format!("{} (key `{}` at line {})", e, sp.key, sp.start_line + 1))?;

            for depth in 1..sp.segments.len() {
                let mut mid = table_prefix.to_vec();
                mid.extend_from_slice(&sp.segments[..depth]);
                if self.sealed_values.contains(&mid)
                    || self.sealed_inline_tables.contains(&mid)
                    || self.array_tables.contains(&mid)
                    || (self.explicit_tables.contains(&mid) && mid.as_slice() != table_prefix)
                    || (self.dotted_closed_tables.contains(&mid)
                        && !local_dotted_tables.contains(&mid))
                {
                    return Err(format!(
                        "conflicting dotted table `{}` at line {}",
                        mid.join("."),
                        sp.start_line + 1
                    ));
                }
                local_dotted_tables.insert(mid);
            }

            let mut full = table_prefix.to_vec();
            full.extend_from_slice(&sp.segments);
            if self.sealed_values.contains(&full)
                || self.sealed_inline_tables.contains(&full)
                || self.explicit_tables.contains(&full)
                || self.implicit_super_tables.contains(&full)
                || local_dotted_tables.contains(&full)
                || self.dotted_closed_tables.contains(&full)
                || self.array_tables.contains(&full)
            {
                return Err(format!(
                    "duplicate or conflicting TOML key `{}` at line {}",
                    full.join("."),
                    sp.start_line + 1
                ));
            }

            if let TomlParsedValue::InlineTable(entries) = &parsed_val {
                register_inline_table_paths(
                    &full,
                    entries,
                    &mut self.sealed_values,
                    &mut self.sealed_inline_tables,
                )?;
            } else {
                self.sealed_values.insert(full);
            }
        }
        self.dotted_closed_tables.extend(local_dotted_tables);
        Ok(())
    }
}

/// Full-file structural TOML v1.0 validator: checks headers, duplicate tables/keys,
/// dotted-key vs explicit-header conflicts, inline tables, string escapes (including 4/5-quote
/// multiline strings), and strict array comma separation.
fn validate_toml_document(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Ok(());
    }
    let lines: Vec<&str> = raw.lines().collect();
    let sections = parse_toml_sections(&lines)?;

    let mut state = TomlDocValidator::default();
    let preamble_end = sections
        .first()
        .map(|s| s.header_line)
        .unwrap_or(lines.len());
    state.validate_block(&lines, &[], 0, preamble_end)?;

    for sec in &sections {
        if sec.is_array_table {
            for depth in 1..sec.segments.len() {
                let prefix = sec.segments[..depth].to_vec();
                if state.sealed_values.contains(&prefix)
                    || state.sealed_inline_tables.contains(&prefix)
                {
                    return Err(format!(
                        "cannot define array-of-tables `[[{}]]` under non-table `{}` at line {}",
                        sec.segments.join("."),
                        prefix.join("."),
                        sec.header_line + 1
                    ));
                }
                state.implicit_super_tables.insert(prefix);
            }
            if state.explicit_tables.contains(&sec.segments)
                || state.implicit_super_tables.contains(&sec.segments)
                || state.dotted_closed_tables.contains(&sec.segments)
                || state.sealed_inline_tables.contains(&sec.segments)
                || state.sealed_values.contains(&sec.segments)
            {
                return Err(format!(
                    "array-of-tables `[[{}]]` conflicts with existing table or key at line {}",
                    sec.segments.join("."),
                    sec.header_line + 1
                ));
            }
            // In TOML v1.0, each new `[[arr]]` element starts a fresh scope for subtables `arr.*`
            let arr_prefix = &sec.segments;
            let is_strict_desc = |p: &Vec<String>| {
                p.len() > arr_prefix.len() && &p[..arr_prefix.len()] == arr_prefix.as_slice()
            };
            state.explicit_tables.retain(|p| !is_strict_desc(p));
            state.implicit_super_tables.retain(|p| !is_strict_desc(p));
            state.dotted_closed_tables.retain(|p| !is_strict_desc(p));
            state.sealed_inline_tables.retain(|p| !is_strict_desc(p));
            state.sealed_values.retain(|p| !is_strict_desc(p));
            state.array_tables.retain(|p| !is_strict_desc(p));
            state.array_tables.insert(sec.segments.clone());
        } else {
            for depth in 1..sec.segments.len() {
                let prefix = sec.segments[..depth].to_vec();
                if state.sealed_values.contains(&prefix)
                    || state.sealed_inline_tables.contains(&prefix)
                {
                    return Err(format!(
                        "cannot reopen inline/scalar `{}` via `[{}]` at line {}",
                        prefix.join("."),
                        sec.segments.join("."),
                        sec.header_line + 1
                    ));
                }
                state.implicit_super_tables.insert(prefix);
            }
            if state.explicit_tables.contains(&sec.segments)
                || state.dotted_closed_tables.contains(&sec.segments)
                || state.sealed_inline_tables.contains(&sec.segments)
                || state.sealed_values.contains(&sec.segments)
                || state.array_tables.contains(&sec.segments)
            {
                return Err(format!(
                    "duplicate or conflicting TOML table `[{}]` at line {}",
                    sec.segments.join("."),
                    sec.header_line + 1
                ));
            }
            state.explicit_tables.insert(sec.segments.clone());
        }
        state.validate_block(&lines, &sec.segments, sec.header_line + 1, sec.end_line)?;
    }

    Ok(())
}

struct CodexAltDroiddomShape {
    command: Option<String>,
    args: Option<Vec<String>>,
}

fn check_codex_alternative_droiddom_shape(
    lines: &[&str],
    sections: &[TomlSection],
) -> Result<Option<CodexAltDroiddomShape>, String> {
    for sec in sections {
        if sec.is_array_table
            && !sec.segments.is_empty()
            && sec.segments[0] == "mcp_servers"
            && (sec.segments.len() == 1 || sec.segments[1] == "droiddom")
        {
            return Err(format!(
                "conflicting array-of-tables `[[{}]]` at line {}; replace it with a `[mcp_servers.droiddom]` table in config.toml",
                sec.segments.join("."),
                sec.header_line + 1
            ));
        }
    }

    let preamble_end = sections
        .first()
        .map(|s| s.header_line)
        .unwrap_or(lines.len());
    let root_spans = parse_section_key_spans(lines, 0, preamble_end)?;
    for sp in &root_spans {
        if sp.segments.first().map(String::as_str) == Some("mcp_servers")
            && (sp.segments.len() == 1
                || sp.segments.get(1).map(String::as_str) == Some("droiddom"))
        {
            return Err(format!(
                "conflicting top-level `{}` definition at line {}; replace it with a `[mcp_servers.droiddom]` table in config.toml",
                sp.key,
                sp.start_line + 1
            ));
        }
    }

    let mut dotted_cmd: Option<String> = None;
    let mut dotted_args: Option<Vec<String>> = None;
    let mut saw_alt = false;

    for sec in sections {
        if !sec.is_array_table && sec.segments.len() == 1 && sec.segments[0] == "mcp_servers" {
            let spans = parse_section_key_spans(lines, sec.header_line + 1, sec.end_line)?;
            for sp in &spans {
                if sp.segments.first().map(String::as_str) != Some("droiddom") {
                    continue;
                }
                saw_alt = true;
                if sp.segments.len() == 1 {
                    let parsed = TomlValueCursor::parse_complete_value(&sp.value_raw)?;
                    if let TomlParsedValue::InlineTable(entries) = parsed {
                        for (k, v) in entries {
                            if k.len() == 1
                                && k[0] == "command"
                                && let TomlParsedValue::Str(s) = v
                            {
                                dotted_cmd = Some(s);
                            } else if k.len() == 1
                                && k[0] == "args"
                                && let TomlParsedValue::Array(arr) = v
                            {
                                let mut strs = Vec::with_capacity(arr.len());
                                for item in arr {
                                    if let TomlParsedValue::Str(s) = item {
                                        strs.push(s);
                                    } else {
                                        return Err(
                                            "non-string element in inline `droiddom.args`".into()
                                        );
                                    }
                                }
                                dotted_args = Some(strs);
                            }
                        }
                    } else {
                        return Err(format!(
                            "`mcp_servers.droiddom` at line {} is not a table",
                            sp.start_line + 1
                        ));
                    }
                } else if sp.segments.len() == 2 && sp.segments[1] == "command" {
                    dotted_cmd = Some(parse_toml_string_literal(&sp.value_raw)?);
                } else if sp.segments.len() == 2 && sp.segments[1] == "args" {
                    dotted_args = Some(parse_toml_string_array(&sp.value_raw)?);
                }
            }
        }
    }

    if saw_alt {
        Ok(Some(CodexAltDroiddomShape {
            command: dotted_cmd,
            args: dotted_args,
        }))
    } else {
        Ok(None)
    }
}

fn inspect_mcp_json_health(path: &Path, managed: bool) -> McpConfigHealth {
    if !path.exists() {
        return if managed {
            McpConfigHealth::NotWired
        } else {
            McpConfigHealth::ManualCli
        };
    }
    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) => return McpConfigHealth::InvalidFormat(e.to_string()),
    };
    if raw.trim().is_empty() {
        return if managed {
            McpConfigHealth::NotWired
        } else {
            McpConfigHealth::ManualCli
        };
    }
    let val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return McpConfigHealth::InvalidFormat(format!("invalid JSON: {}", e)),
    };
    let Some(obj) = val.as_object() else {
        return McpConfigHealth::InvalidFormat("root is not a JSON object".into());
    };
    let Some(servers) = obj.get("mcpServers") else {
        return if managed {
            McpConfigHealth::NotWired
        } else {
            McpConfigHealth::ManualCli
        };
    };
    let Some(srv_map) = servers.as_object() else {
        return McpConfigHealth::InvalidFormat(format!(
            "`mcpServers` is {} (expected object)",
            json_type_name(servers)
        ));
    };
    let Some(entry_val) = srv_map.get("droiddom") else {
        return if managed {
            McpConfigHealth::NotWired
        } else {
            McpConfigHealth::ManualCli
        };
    };
    let Some(entry) = entry_val.as_object() else {
        return McpConfigHealth::Incomplete("`mcpServers.droiddom` is not a JSON object".into());
    };
    let Some(cmd) = entry
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return McpConfigHealth::Incomplete("missing non-empty `command`".into());
    };
    let Some(args) = entry.get("args").and_then(|v| v.as_array()) else {
        return McpConfigHealth::Incomplete("missing `args` array".into());
    };
    let args_strs: Option<Vec<&str>> = args.iter().map(|v| v.as_str()).collect();
    let Some(args_strs) = args_strs else {
        return McpConfigHealth::Incomplete("`args` contains non-string element".into());
    };
    if !args_strs.contains(&"mcp") {
        return McpConfigHealth::Incomplete("`args` does not include `mcp` subcommand".into());
    }
    if !command_binary_exists(cmd) {
        return McpConfigHealth::MissingBinary(cmd.to_string());
    }
    McpConfigHealth::Ready
}

fn inspect_codex_toml_health(path: &Path) -> McpConfigHealth {
    if !path.exists() {
        return McpConfigHealth::NotWired;
    }
    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) => return McpConfigHealth::InvalidFormat(e.to_string()),
    };
    if raw.trim().is_empty() {
        return McpConfigHealth::NotWired;
    }
    if let Err(e) = validate_toml_document(&raw) {
        return McpConfigHealth::InvalidFormat(e);
    }
    let lines: Vec<&str> = raw.lines().collect();
    let sections = match parse_toml_sections(&lines) {
        Ok(s) => s,
        Err(e) => return McpConfigHealth::InvalidFormat(e),
    };
    let alt_shape = match check_codex_alternative_droiddom_shape(&lines, &sections) {
        Ok(alt) => alt,
        Err(e) => return McpConfigHealth::InvalidFormat(e),
    };
    let target_segs = ["mcp_servers", "droiddom"];
    let matching: Vec<&TomlSection> = sections
        .iter()
        .filter(|s| {
            !s.is_array_table
                && s.segments.len() == 2
                && s.segments[0] == target_segs[0]
                && s.segments[1] == target_segs[1]
        })
        .collect();
    if matching.is_empty() {
        if let Some(alt) = alt_shape {
            let Some(cmd) = alt.command.filter(|c| !c.trim().is_empty()) else {
                return McpConfigHealth::Incomplete(
                    "missing/empty `command` in `[mcp_servers]` droiddom definition".into(),
                );
            };
            let Some(args) = alt.args else {
                return McpConfigHealth::Incomplete(
                    "missing `args` in `[mcp_servers]` droiddom definition".into(),
                );
            };
            if !args.iter().any(|a| a == "mcp") {
                return McpConfigHealth::Incomplete(
                    "`args` does not include `mcp` subcommand".into(),
                );
            }
            if !command_binary_exists(&cmd) {
                return McpConfigHealth::MissingBinary(cmd);
            }
            return McpConfigHealth::Ready;
        }
        return McpConfigHealth::NotWired;
    }
    if matching.len() > 1 {
        return McpConfigHealth::InvalidFormat("duplicate [mcp_servers.droiddom] sections".into());
    }
    let sec = matching[0];
    let spans = match parse_section_key_spans(&lines, sec.header_line + 1, sec.end_line) {
        Ok(sp) => sp,
        Err(e) => return McpConfigHealth::InvalidFormat(e),
    };
    let Some(cmd_span) = spans
        .iter()
        .find(|s| s.segments.len() == 1 && s.segments[0] == "command")
    else {
        return McpConfigHealth::Incomplete("missing `command` in [mcp_servers.droiddom]".into());
    };
    let cmd = match parse_toml_string_literal(&cmd_span.value_raw) {
        Ok(c) if !c.trim().is_empty() => c,
        _ => return McpConfigHealth::Incomplete("invalid/empty `command` string".into()),
    };
    let Some(args_span) = spans
        .iter()
        .find(|s| s.segments.len() == 1 && s.segments[0] == "args")
    else {
        return McpConfigHealth::Incomplete("missing `args` in [mcp_servers.droiddom]".into());
    };
    let args = match parse_toml_string_array(&args_span.value_raw) {
        Ok(a) => a,
        Err(e) => return McpConfigHealth::Incomplete(format!("invalid `args`: {}", e)),
    };
    if !args.iter().any(|a| a == "mcp") {
        return McpConfigHealth::Incomplete("`args` does not include `mcp` subcommand".into());
    }
    if !command_binary_exists(&cmd) {
        return McpConfigHealth::MissingBinary(cmd);
    }
    McpConfigHealth::Ready
}

#[allow(dead_code)]
fn mcp_json_has_droiddom(path: &Path) -> Result<bool, String> {
    match inspect_mcp_json_health(path, true) {
        McpConfigHealth::Ready => Ok(true),
        McpConfigHealth::NotWired | McpConfigHealth::ManualCli => Ok(false),
        McpConfigHealth::Incomplete(_) | McpConfigHealth::MissingBinary(_) => Ok(false),
        McpConfigHealth::InvalidFormat(e) => Err(e),
    }
}

#[allow(dead_code)]
fn codex_toml_has_droiddom(path: &Path) -> bool {
    matches!(inspect_codex_toml_health(path), McpConfigHealth::Ready)
}

fn format_health_column(health: &McpConfigHealth, base_note: &str) -> (&'static str, String) {
    match health {
        McpConfigHealth::Ready => ("READY ✓", base_note.to_string()),
        McpConfigHealth::NotWired => ("Not wired", base_note.to_string()),
        McpConfigHealth::ManualCli => ("Manual CLI", base_note.to_string()),
        McpConfigHealth::Incomplete(reason) => ("INCOMPLETE !", format!("Incomplete: {}", reason)),
        McpConfigHealth::MissingBinary(cmd) => ("MISSING BIN !", format!("Missing exe: {}", cmd)),
        McpConfigHealth::InvalidFormat(err) => ("INVALID CFG !", format!("Parse error: {}", err)),
    }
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
        "AI Agent", "Detected", "SKILL.md", "MCP Config", "Notes"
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
        let (mcp_status, note_text) = match &spec.mcp_config {
            Some(McpConfigSpec::JsonFile { path, managed }) => {
                let health = inspect_mcp_json_health(path, *managed);
                format_health_column(&health, spec.note)
            }
            Some(McpConfigSpec::CodexToml { path }) => {
                let health = inspect_codex_toml_health(path);
                format_health_column(&health, spec.note)
            }
            None => ("n/a", spec.note.to_string()),
        };
        println!(
            "| {:<18} | {:<9} | {:<10} | {:<15} | {:<32} |",
            spec.display_name,
            if installed { "YES" } else { "-" },
            skill_status,
            mcp_status,
            note_text
        );
    }
    println!();
    println!(
        "Tip: Run `droiddom --visual connect all` (or `--headless`) to write SKILL.md + managed MCP configs."
    );
    println!(
        "     For Claude Code MCP, also run the printed `claude mcp add --scope user droiddom ...` command."
    );
    Ok(())
}

pub fn print_connect_snippets(visual: bool) {
    let bin = current_binary_path();
    let escaped_toml_bin = escape_toml_basic_string(&bin);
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
    println!("command = \"{}\"", escaped_toml_bin);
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

fn format_skill_file_content(bin: &str, on_path: bool) -> String {
    if on_path {
        format!(
            "{}\n## Installed Binary Path\n\n`droiddom` is available on `PATH` (exact binary: `{}`).\n",
            DROIDDOM_SKILL_GUIDE.trim_end(),
            bin
        )
    } else {
        format!(
            "{}\n## Installed Binary Path\n\n`droiddom` is **not** currently on `PATH`. Invoke the exact binary path directly for all CLI commands (`\"{}\"` instead of bare `droiddom`), or add its parent directory to `PATH`.\n",
            DROIDDOM_SKILL_GUIDE.trim_end(),
            bin
        )
    }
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
    let on_path = resolve_command_on_path("droiddom").is_some();
    let customized = format_skill_file_content(&bin, on_path);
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
    upsert_mcp_json_file_with_bin(json_path, &bin, visual, dry_run)
}

fn upsert_mcp_json_file_with_bin(
    json_path: &Path,
    bin: &str,
    visual: bool,
    dry_run: bool,
) -> Result<String, String> {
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
        // Merge ONLY `command` and `args`, preserving custom `env`, `timeout`, or other fields (`P1-33`)
        match srv_map.get_mut("droiddom") {
            Some(existing) => {
                let Some(entry_obj) = existing.as_object_mut() else {
                    return Err(format!(
                        "Expected `mcpServers.droiddom` to be a JSON object in {} (found {}); refusing to overwrite",
                        json_path.display(),
                        json_type_name(existing)
                    ));
                };
                entry_obj.insert("command".to_string(), json!(bin));
                entry_obj.insert("args".to_string(), json!(args));
            }
            None => {
                srv_map.insert(
                    "droiddom".to_string(),
                    json!({
                        "command": bin,
                        "args": args
                    }),
                );
            }
        }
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

fn upsert_codex_toml_content(raw: &str, bin: &str, args: &[&str]) -> Result<String, String> {
    let escaped_bin = escape_toml_basic_string(bin);
    let args_str =
        serde_json::to_string(&args).unwrap_or_else(|_| "[\"mcp\",\"--headless\"]".into());
    let cmd_line = format!("command = \"{}\"", escaped_bin);
    let args_line = format!("args = {}", args_str);

    if raw.trim().is_empty() {
        let fresh = format!("[mcp_servers.droiddom]\n{}\n{}\n", cmd_line, args_line);
        validate_toml_document(&fresh)?;
        return Ok(fresh);
    }

    validate_toml_document(raw)?;

    let lines: Vec<&str> = raw.lines().collect();
    let sections = parse_toml_sections(&lines)?;
    if check_codex_alternative_droiddom_shape(&lines, &sections)?.is_some() {
        return Err(
            "Refusing to modify Codex config.toml because `droiddom` is already defined under `[mcp_servers]` via inline table or dotted keys (`droiddom = { ... }` / `droiddom.*`); convert it to a `[mcp_servers.droiddom]` table section first instead of writing duplicate headers."
                .into(),
        );
    }

    let matching: Vec<&TomlSection> = sections
        .iter()
        .filter(|s| {
            !s.is_array_table
                && s.segments.len() == 2
                && s.segments[0] == "mcp_servers"
                && s.segments[1] == "droiddom"
        })
        .collect();

    if matching.len() > 1 {
        return Err(
            "Refusing to modify Codex config.toml with duplicate [mcp_servers.droiddom] sections"
                .into(),
        );
    }

    if matching.is_empty() {
        let appended = format!(
            "{}\n\n[mcp_servers.droiddom]\n{}\n{}\n",
            raw.trim_end(),
            cmd_line,
            args_line
        );
        validate_toml_document(&appended)?;
        return Ok(appended);
    }

    let sec = matching[0];
    let spans = parse_section_key_spans(&lines, sec.header_line + 1, sec.end_line)?;
    if spans
        .iter()
        .any(|s| s.segments.len() > 1 && (s.segments[0] == "command" || s.segments[0] == "args"))
    {
        return Err(
            "Refusing to overwrite conflicting dotted `command.*` or `args.*` subkeys inside `[mcp_servers.droiddom]`"
                .into(),
        );
    }
    let cmd_span = spans
        .iter()
        .find(|s| s.segments.len() == 1 && s.segments[0] == "command");
    let args_span = spans
        .iter()
        .find(|s| s.segments.len() == 1 && s.segments[0] == "args");

    let mut insert_before = sec.end_line;
    while insert_before > sec.header_line + 1 && lines[insert_before - 1].trim().is_empty() {
        insert_before -= 1;
    }

    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len() + 2);
    for line in &lines[..=sec.header_line] {
        out_lines.push((*line).to_string());
    }

    let mut idx = sec.header_line + 1;
    let mut wrote_cmd = false;
    let mut wrote_args = false;
    while idx < sec.end_line {
        if idx == insert_before {
            if !wrote_cmd && cmd_span.is_none() {
                out_lines.push(cmd_line.clone());
                wrote_cmd = true;
            }
            if !wrote_args && args_span.is_none() {
                out_lines.push(args_line.clone());
                wrote_args = true;
            }
        }
        if let Some(sp) = cmd_span
            && idx == sp.start_line
        {
            out_lines.push(cmd_line.clone());
            wrote_cmd = true;
            idx = sp.end_line + 1;
            continue;
        }
        if let Some(sp) = args_span
            && idx == sp.start_line
        {
            out_lines.push(args_line.clone());
            wrote_args = true;
            idx = sp.end_line + 1;
            continue;
        }
        out_lines.push(lines[idx].to_string());
        idx += 1;
    }
    if !wrote_cmd {
        out_lines.push(cmd_line);
    }
    if !wrote_args {
        out_lines.push(args_line);
    }
    for line in &lines[sec.end_line..] {
        out_lines.push((*line).to_string());
    }

    let mut result = out_lines.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    validate_toml_document(&result)?;
    Ok(result)
}

fn upsert_codex_toml(toml_path: &Path, visual: bool, dry_run: bool) -> Result<String, String> {
    let bin = current_binary_path();
    upsert_codex_toml_with_bin(toml_path, &bin, visual, dry_run)
}

fn upsert_codex_toml_with_bin(
    toml_path: &Path,
    bin: &str,
    visual: bool,
    dry_run: bool,
) -> Result<String, String> {
    let args = mcp_args(visual);

    if dry_run {
        return Ok(format!(
            "[DRY-RUN] Would upsert [mcp_servers.droiddom] ({:?}) in {}",
            args,
            toml_path.display()
        ));
    }

    if !toml_path.exists() {
        let updated = upsert_codex_toml_content("", bin, &args)?;
        if let Some(parent) = toml_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        atomic_write_file(toml_path, updated.as_bytes())?;
        return Ok(format!(
            "Created [mcp_servers.droiddom] ({:?}) -> {}",
            args,
            toml_path.display()
        ));
    }

    let raw = fs::read_to_string(toml_path).map_err(|e| e.to_string())?;
    let updated = upsert_codex_toml_content(&raw, bin, &args).map_err(|e| {
        format!(
            "Refusing to overwrite malformed TOML {}: {}",
            toml_path.display(),
            e
        )
    })?;
    preserve_original_backup(toml_path, "toml.droiddom.bak", &raw);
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
            let bin = current_binary_path();
            let flag = if visual { "--visual" } else { "--headless" };
            messages.push(format!(
                "Manual: Claude Code MCP is NOT auto-wired; run `claude mcp add --scope user droiddom -- \"{}\" mcp {}`",
                bin, flag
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
        let original = r#"{"mcpServers": {"other": {"command": "foo"}, "droiddom": {"command": "old", "args": ["mcp"], "env": {"DROIDDOM_ADB": "/custom/adb"}, "timeout": 30000}}}"#;
        fs::write(&cfg, original).unwrap();
        upsert_mcp_json_file(&cfg, false, false).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        assert!(mcp_json_has_droiddom(&cfg).unwrap());

        let parsed: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(
            parsed["mcpServers"]["droiddom"]["args"],
            json!(["mcp", "--headless"])
        );
        // Custom fields MUST be preserved (`P1-33`)
        assert_eq!(
            parsed["mcpServers"]["droiddom"]["env"]["DROIDDOM_ADB"],
            "/custom/adb"
        );
        assert_eq!(parsed["mcpServers"]["droiddom"]["timeout"], 30000);

        // 3. Second run updates config to visual, but MUST NOT overwrite original .bak or custom fields!
        upsert_mcp_json_file(&cfg, true, false).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        let parsed2: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(
            parsed2["mcpServers"]["droiddom"]["args"],
            json!(["mcp", "--visual"])
        );
        assert_eq!(parsed2["mcpServers"]["droiddom"]["timeout"], 30000);

        // 4. Health checks reject incomplete `{}` and missing binaries (`P1-33`)
        let empty_entry = dir.join("incomplete.json");
        fs::write(&empty_entry, r#"{"mcpServers": {"droiddom": {}}}"#).unwrap();
        assert!(matches!(
            inspect_mcp_json_health(&empty_entry, true),
            McpConfigHealth::Incomplete(_)
        ));

        let missing_bin = dir.join("missing_bin.json");
        fs::write(
            &missing_bin,
            r#"{"mcpServers": {"droiddom": {"command": "/nonexistent/path/to/droiddom_missing", "args": ["mcp", "--headless"]}}}"#,
        )
        .unwrap();
        assert!(matches!(
            inspect_mcp_json_health(&missing_bin, true),
            McpConfigHealth::MissingBinary(_)
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_codex_toml_section_aware_upsert_escaping_and_health() {
        let dir = temp_test_dir("toml");
        let cfg = dir.join("config.toml");
        let bak = cfg.with_extension("toml.droiddom.bak");

        // Create a real dummy executable file for `MissingBinary` vs `Ready` checks
        let fake_exe = dir.join("droiddom-test-bin");
        fs::write(&fake_exe, b"bin").unwrap();
        let fake_exe_str = fake_exe.to_string_lossy().to_string();

        // 1. Comments and multiline strings containing `[mcp_servers.droiddom]` MUST NOT fool parser (`P1-33`)
        let original = concat!(
            "# Example: [mcp_servers.droiddom]\n",
            "prompt = \"\"\"\n",
            "[mcp_servers.droiddom]\n",
            "command = \"fake\"\n",
            "\"\"\"\n",
            "model = \"gpt-5\"\n"
        );
        fs::write(&cfg, original).unwrap();
        assert_eq!(inspect_codex_toml_health(&cfg), McpConfigHealth::NotWired);

        upsert_codex_toml_with_bin(&cfg, &fake_exe_str, false, false).unwrap();
        assert_eq!(inspect_codex_toml_health(&cfg), McpConfigHealth::Ready);
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        let first = fs::read_to_string(&cfg).unwrap();
        assert!(first.contains("[\"mcp\",\"--headless\"]"));
        assert!(
            first.contains("prompt = \"\"\"\n[mcp_servers.droiddom]\ncommand = \"fake\"\n\"\"\"")
        );

        // 2. Preserves custom keys inside `[mcp_servers.droiddom]`, handles multiline `args`, and preserves sub-table `[mcp_servers.droiddom.env]`
        let complex = "  [mcp_servers.droiddom] # user comment\ncommand = \"old\"\nstartup_timeout_sec = 45\nargs = [\n  \"mcp\",\n  \"--headless\"\n]\n\n[mcp_servers.droiddom.env]\nDROIDDOM_ADB = \"/opt/adb\"\n";
        fs::write(&cfg, complex).unwrap();
        upsert_codex_toml_with_bin(&cfg, &fake_exe_str, true, false).unwrap();
        let second = fs::read_to_string(&cfg).unwrap();
        assert!(second.contains("startup_timeout_sec = 45"));
        assert!(second.contains("[mcp_servers.droiddom.env]\nDROIDDOM_ADB = \"/opt/adb\""));
        assert!(second.contains("[\"mcp\",\"--visual\"]"));
        assert_eq!(inspect_codex_toml_health(&cfg), McpConfigHealth::Ready);

        // 3. Escapes Windows backslashes and double quotes cleanly
        let tricky_bin = r#"C:\Program Files\Droid "DOM"\droiddom.exe"#;
        let escaped_toml =
            upsert_codex_toml_content("", tricky_bin, &["mcp", "--headless"]).unwrap();
        assert!(
            escaped_toml.contains(r#"command = "C:\\Program Files\\Droid \"DOM\"\\droiddom.exe""#)
        );

        // 4. Bare empty header -> Incomplete; nonexistent exe -> MissingBinary; unterminated multiline string -> refused
        let bare = dir.join("bare.toml");
        fs::write(&bare, "[mcp_servers.droiddom]\n").unwrap();
        assert!(matches!(
            inspect_codex_toml_health(&bare),
            McpConfigHealth::Incomplete(_)
        ));

        let missing = dir.join("missing.toml");
        fs::write(
            &missing,
            "[mcp_servers.droiddom]\ncommand = \"/nonexistent/droiddom\"\nargs = [\"mcp\"]\n",
        )
        .unwrap();
        assert!(matches!(
            inspect_codex_toml_health(&missing),
            McpConfigHealth::MissingBinary(_)
        ));

        let broken = dir.join("broken.toml");
        fs::write(&broken, "note = \"\"\"\nunclosed\n").unwrap();
        assert!(upsert_codex_toml_with_bin(&broken, &fake_exe_str, false, false).is_err());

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

    #[test]
    fn test_codex_toml_dotted_keys_inline_tables_multiline_quotes_and_array_commas() {
        let dir = temp_test_dir("toml_x74");
        let fake_exe = dir.join("droiddom-bin");
        fs::write(&fake_exe, b"bin").unwrap();
        let fake_exe_str = fake_exe.to_string_lossy().to_string();

        // 1. Dotted keys under `[mcp_servers]` MUST be refused instead of writing duplicate `[mcp_servers.droiddom]`
        let dotted_cfg = format!(
            "[mcp_servers]\ndroiddom.command = \"{}\"\ndroiddom.args = [\"mcp\", \"--headless\"]\n",
            escape_toml_basic_string(&fake_exe_str)
        );
        let err_dotted =
            upsert_codex_toml_content(&dotted_cfg, &fake_exe_str, &["mcp", "--visual"])
                .unwrap_err();
        assert!(err_dotted.contains("[mcp_servers]"));
        assert!(err_dotted.contains("[mcp_servers.droiddom]"));

        // 2. Inline table `droiddom = { ... }` under `[mcp_servers]` MUST be refused instead of duplicating
        let inline_cfg = format!(
            "[mcp_servers]\ndroiddom = {{ command = \"{}\", args = [\"mcp\", \"--headless\"] }}\n",
            escape_toml_basic_string(&fake_exe_str)
        );
        let err_inline =
            upsert_codex_toml_content(&inline_cfg, &fake_exe_str, &["mcp", "--visual"])
                .unwrap_err();
        assert!(err_inline.contains("inline table"));

        // Health inspection recognizes valid inline table / dotted keys, and rejects conflicting duplicate shapes
        let inline_path = dir.join("inline.toml");
        fs::write(&inline_path, &inline_cfg).unwrap();
        assert_eq!(
            inspect_codex_toml_health(&inline_path),
            McpConfigHealth::Ready
        );

        let collided_path = dir.join("collided.toml");
        fs::write(
            &collided_path,
            format!(
                "{}\n[mcp_servers.droiddom]\ncommand = \"x\"\nargs = [\"mcp\"]\n",
                dotted_cfg
            ),
        )
        .unwrap();
        assert!(matches!(
            inspect_codex_toml_health(&collided_path),
            McpConfigHealth::InvalidFormat(_)
        ));

        // 3. 4-quote and 5-quote multiline basic & literal strings MUST parse and upsert cleanly
        let four_five_quotes = concat!(
            "banner4 = \"\"\"\"starts and ends with quote\"\"\"\"\n",
            "banner5 = \"\"\"\"\"two quotes at boundary\"\"\"\"\"\n",
            "lit4 = ''''single-quoted boundary''''\n",
            "lit5 = '''''two single quotes'''''\n",
            "multi4 = \"\"\"\nline one\n\"quoted tail\"\"\"\"\n"
        );
        let updated =
            upsert_codex_toml_content(four_five_quotes, &fake_exe_str, &["mcp", "--headless"])
                .expect("4/5-quote multiline TOML strings must succeed");
        assert!(updated.contains("[mcp_servers.droiddom]"));
        assert!(validate_toml_document(&updated).is_ok());

        // 6+ consecutive quotes inside multiline string is illegal TOML v1.0
        let six_quotes = "bad = \"\"\"hello\"\"\"\"\"\"\n";
        assert!(upsert_codex_toml_content(six_quotes, &fake_exe_str, &["mcp"]).is_err());

        // 4. Missing, leading, or duplicate commas inside TOML arrays MUST be rejected
        assert!(parse_toml_string_array("[\"mcp\" \"--headless\"]").is_err());
        assert!(parse_toml_string_array("[ , \"mcp\"]").is_err());
        assert!(parse_toml_string_array("[\"mcp\",, \"--headless\"]").is_err());
        assert_eq!(
            parse_toml_string_array("[\"mcp\", \"--headless\",]").unwrap(),
            vec!["mcp", "--headless"]
        );

        let missing_comma_doc =
            "[mcp_servers.droiddom]\ncommand = \"droiddom\"\nargs = [\"mcp\" \"--headless\"]\n";
        assert!(validate_toml_document(missing_comma_doc).is_err());
        assert!(
            upsert_codex_toml_content(missing_comma_doc, &fake_exe_str, &["mcp", "--headless"])
                .is_err()
        );

        // 5. `format_skill_file_content` gives honest guidance when binary is NOT on PATH (`X-P2-16`)
        let on_path_doc = format_skill_file_content("/opt/droiddom/droiddom", true);
        assert!(on_path_doc.contains("available on `PATH`"));
        let off_path_doc = format_skill_file_content("/opt/droiddom/droiddom", false);
        assert!(off_path_doc.contains("**not** currently on `PATH`"));
        assert!(off_path_doc.contains("\"/opt/droiddom/droiddom\""));

        let _ = fs::remove_dir_all(&dir);
    }
}
