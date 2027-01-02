//! Profile role defaults (`console`, `worker`, `reviewer`, `planner`) and
//! `--role` resolution (#519, #543, part of #517).
//!
//! This module is the single source of truth for the list of roles; CLI help,
//! error messages, and MCP schemas derive their role lists from [`AgentRole`].
//!
//! Each role stores an optional `(agent, model, effort)` override on `Profile`
//! in `workspaces.json` v2. Unrecognized role names, extra fields (leaving room
//! for future per-profile sign-in bindings #427/#536 and workspace overrides),
//! invalid strings, and non-object values are preserved verbatim with warnings
//! so `workspaces.json` is never quarantined and agents are never silently
//! substituted.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Map, Value};

use crate::agent_catalog::{self, AgentKind};

/// The four agent roles that can have defaults on a Profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRole {
    Console,
    Worker,
    Reviewer,
    Planner,
}

impl AgentRole {
    pub const ALL: [Self; 4] = [Self::Console, Self::Worker, Self::Reviewer, Self::Planner];
    pub const NAMES: [&'static str; Self::ALL.len()] = {
        let mut names = [""; Self::ALL.len()];
        let mut i = 0;
        while i < Self::ALL.len() {
            names[i] = Self::ALL[i].as_str();
            i += 1;
        }
        names
    };

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.as_str() == raw)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Console => "console",
            Self::Worker => "worker",
            Self::Reviewer => "reviewer",
            Self::Planner => "planner",
        }
    }

    /// Built-in default when neither Profile nor CLI flags specify this role.
    pub fn default_spec(self) -> RoleSpec {
        match self {
            Self::Console => RoleSpec {
                agent: "claude".to_owned(),
                model: Some("opus".to_owned()),
                effort: Some("low".to_owned()),
            },
            Self::Worker => RoleSpec {
                agent: "agy".to_owned(),
                model: Some("gemini-helium".to_owned()),
                effort: Some("high".to_owned()),
            },
            Self::Reviewer => RoleSpec {
                agent: "codex".to_owned(),
                model: Some("gpt-6.3-astra".to_owned()),
                effort: Some("persistent".to_owned()),
            },
            Self::Planner => RoleSpec {
                agent: "claude".to_owned(),
                model: Some("opus".to_owned()),
                effort: Some("high".to_owned()),
            },
        }
    }

    /// Built-in default write mode for this role. For `reviewer`, derived from
    /// [`read_only_support`] for the default agent; `planner` is always
    /// writable (`Some(false)`).
    pub fn read_only_flag(self) -> Option<bool> {
        match self {
            Self::Reviewer => {
                let spec = self.default_spec();
                Some(matches!(
                    AgentKind::parse(&spec.agent).map(read_only_support),
                    Some(ReadOnlySupport::Supported { .. })
                ))
            }
            Self::Planner => Some(false),
            Self::Console | Self::Worker => None,
        }
    }

    /// Human-readable write-mode note for CLI text output for this role's
    /// default write mode.
    pub fn read_only_note(self) -> Option<&'static str> {
        read_only_note_for(self, self.read_only_flag())
    }

    /// Whether this role has a read-only mode defined by `#515` (supported or
    /// refused without `--writable`).
    pub const fn enforces_read_only(self) -> bool {
        matches!(self, Self::Reviewer)
    }
}

/// Measured interactive read-only support for an agent (#515, `docs/agents.md`).
///
/// This is the single source of truth for which agents can run `--role reviewer`
/// in read-only mode. Adding read-only support for another agent (for example
/// Codex after its second measurement) changes only this table and its argument
/// builder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnlySupport {
    /// Reliable interactive read-only mode measured on a real CLI.
    Supported {
        /// Version recorded in `docs/agents.md`.
        measured_version: &'static str,
    },
    /// No reliable interactive read-only mode exists (refused without `--writable`).
    Unsupported {
        /// Plain-language reason shown in errors and `rusterm profile roles`.
        reason: &'static str,
    },
}

/// Single table of measured interactive read-only support per agent (#515).
pub const fn read_only_support(agent: AgentKind) -> ReadOnlySupport {
    match agent {
        AgentKind::Claude => ReadOnlySupport::Supported {
            measured_version: "2.1.358",
        },
        AgentKind::Agy => ReadOnlySupport::Unsupported {
            reason: "agy can run git outside its sandbox with allowed git rules and cannot report over a Unix socket inside the sandbox (docs/agents.md)",
        },
        AgentKind::Codex => ReadOnlySupport::Supported {
            measured_version: "0.180.0",
        },
    }
}

/// Returns the fixed, measured read-only CLI flags (without `--settings` or
/// Codex `-c mcp_servers...`) for an agent when supported. No bypass flags are
/// ever included.
pub const fn read_only_flags(agent: AgentKind) -> &'static [&'static str] {
    match agent {
        AgentKind::Claude => &[
            "--permission-mode",
            "dontAsk",
            "--tools",
            "Read,Glob,Grep,Bash",
        ],
        AgentKind::Codex => &["--sandbox", "read-only", "--ask-for-approval", "never"],
        AgentKind::Agy => &[],
    }
}

/// Encodes `text` as a TOML 1.0 basic string (`"..."`).
fn toml_basic_string(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str(r#"\""#),
            '\\' => out.push_str(r"\\"),
            '\u{0008}' => out.push_str(r"\b"),
            '\u{000C}' => out.push_str(r"\f"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if (c as u32) <= 0x1F || c == '\u{007F}' => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Builds the measured Codex A10 per-session MCP `-c` arguments exposing only
/// message reporting (`rusterm_send_message`) and user questions
/// (`rusterm_ask_user`), never tab-opening or typing tools (#515).
pub fn codex_read_only_mcp_args(
    exe: &std::path::Path,
    control_socket: &std::path::Path,
) -> Result<Vec<String>, String> {
    let exe_str = exe
        .to_str()
        .ok_or_else(|| "cannot encode executable path as UTF-8 for Codex MCP".to_owned())?;
    let sock_str = control_socket
        .to_str()
        .ok_or_else(|| "cannot encode control socket path as UTF-8 for Codex MCP".to_owned())?;
    if exe_str.contains('\0') || sock_str.contains('\0') {
        return Err("path contains NUL byte; refusing to start Codex read-only MCP".into());
    }
    let srv = crate::names::CLI;
    let sock_var = crate::names::var!("SOCKET");
    let send_tool = format!("{srv}_send_message");
    let ask_tool = format!("{srv}_ask_user");
    Ok(vec![
        "-c".to_owned(),
        format!("mcp_servers.{srv}.command={}", toml_basic_string(exe_str)),
        "-c".to_owned(),
        format!("mcp_servers.{srv}.args=[\"mcp\"]"),
        "-c".to_owned(),
        format!(
            "mcp_servers.{srv}.env={{{sock_var}={}}}",
            toml_basic_string(sock_str)
        ),
        "-c".to_owned(),
        format!("mcp_servers.{srv}.enabled_tools=[\"{send_tool}\", \"{ask_tool}\"]"),
        "-c".to_owned(),
        format!("mcp_servers.{srv}.tools.{send_tool}.approval_mode=\"approve\""),
        "-c".to_owned(),
        format!("mcp_servers.{srv}.tools.{ask_tool}.approval_mode=\"approve\""),
    ])
}

/// Checks `$CODEX_HOME/rules/*.rules` for `decision = "allow"` prefix rules
/// that can run writing or arbitrary commands outside Codex's sandbox.
/// Because Codex has no CLI flag to ignore rule files for one start
/// (`docs/agents.md`, A10), any such rule (or unreadable rules directory/file)
/// refuses Codex in read-only mode until the user removes it or opts in with
/// `--writable`.
pub fn codex_rules_refusal(codex_home: &std::path::Path) -> Option<String> {
    let rules_dir = codex_home.join("rules");
    let entries = match std::fs::read_dir(&rules_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            return Some(format!(
                "--role reviewer with codex is refused: cannot inspect Codex rules folder {}: {err}. Choose another agent (for example --agent claude) or pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
                rules_dir.display()
            ));
        }
    };
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("rules") {
                    paths.push(p);
                }
            }
            Err(err) => {
                return Some(format!(
                    "--role reviewer with codex is refused: cannot list Codex rules folder {}: {err}. Choose another agent (for example --agent claude) or pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
                    rules_dir.display()
                ));
            }
        }
    }
    paths.sort();
    for path in paths {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                return Some(format!(
                    "--role reviewer with codex is refused: cannot read Codex rules file {}: {err}. Choose another agent (for example --agent claude) or pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
                    path.display()
                ));
            }
        };
        if let Some(detail) = find_writable_codex_allow_rule(&text) {
            return Some(format!(
                "--role reviewer with codex is refused: Codex rules file {} contains an allow rule ({detail}) that runs outside the sandbox, and Codex has no flag to skip rule files (docs/agents.md). Remove the writable allow rule, choose another agent (for example --agent claude), or pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
                path.display()
            ));
        }
    }
    None
}

fn find_writable_codex_allow_rule(text: &str) -> Option<String> {
    // Strip `#` comments outside quotes so commented examples do not block.
    let mut stripped = String::with_capacity(text.len());
    for line in text.lines() {
        let mut in_quote: Option<char> = None;
        let mut escaped = false;
        for ch in line.chars() {
            match in_quote {
                Some(q) => {
                    stripped.push(ch);
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == q {
                        in_quote = None;
                    }
                }
                None => {
                    if ch == '#' {
                        break;
                    }
                    if ch == '"' || ch == '\'' {
                        in_quote = Some(ch);
                    }
                    stripped.push(ch);
                }
            }
        }
        stripped.push('\n');
    }

    let mut rest = stripped.as_str();
    while let Some(idx) = rest.find("prefix_rule") {
        let after = rest[idx + "prefix_rule".len()..].trim_start();
        let Some(body_start) = after.strip_prefix('(') else {
            rest = &rest[idx + "prefix_rule".len()..];
            continue;
        };
        let mut depth = 1usize;
        let mut in_quote: Option<char> = None;
        let mut escaped = false;
        let mut end = None;
        for (off, ch) in body_start.char_indices() {
            match in_quote {
                Some(q) => {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == q {
                        in_quote = None;
                    }
                }
                None => match ch {
                    '"' | '\'' => in_quote = Some(ch),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(off);
                            break;
                        }
                    }
                    _ => {}
                },
            }
        }
        let Some(end) = end else {
            return Some("unterminated prefix_rule".to_owned());
        };
        let call = &body_start[..end];
        let decision = extract_rule_string(call, "decision");
        if matches!(decision.as_deref(), Some("prompt") | Some("forbidden")) {
            rest = &body_start[end + 1..];
            continue;
        }
        // Treat explicit `allow` or any unrecognized/missing decision as unsafe.
        if decision.as_deref() != Some("allow") {
            return Some("unrecognized decision in prefix_rule".to_owned());
        }
        let Some(tokens) = extract_rule_pattern(call) else {
            return Some("unparseable pattern in allow rule".to_owned());
        };
        if !is_safe_read_only_codex_prefix(&tokens) {
            return Some(format!("pattern = {tokens:?}"));
        }
        rest = &body_start[end + 1..];
    }
    None
}

fn extract_rule_string(call: &str, key: &str) -> Option<String> {
    let idx = call.find(key)?;
    let after = call[idx + key.len()..].trim_start();
    let after = after.strip_prefix('=')?.trim_start();
    let quote = after.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let chars = after[quote.len_utf8()..].chars();
    let mut out = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn extract_rule_pattern(call: &str) -> Option<Vec<String>> {
    let idx = call.find("pattern")?;
    let after = call[idx + "pattern".len()..].trim_start();
    let after = after.strip_prefix('=')?.trim_start();
    let inner = after.strip_prefix('[')?;
    let mut tokens = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(' ' | '\t' | '\n' | '\r' | ',')) {
            chars.next();
        }
        match chars.peek() {
            Some(']') => return (!tokens.is_empty()).then_some(tokens),
            Some('"' | '\'') => {
                let quote = chars.next().unwrap();
                let mut tok = String::new();
                let mut escaped = false;
                let mut closed = false;
                for ch in chars.by_ref() {
                    if escaped {
                        tok.push(ch);
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == quote {
                        closed = true;
                        break;
                    } else {
                        tok.push(ch);
                    }
                }
                if !closed {
                    return None;
                }
                tokens.push(tok);
            }
            _ => return None,
        }
    }
}

fn is_safe_read_only_codex_prefix(tokens: &[String]) -> bool {
    let refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["git", "status" | "diff" | "log" | "show" | "rev-parse"]
        | ["gh", "pr", "view" | "diff" | "checks" | "list"]
        | ["gh", "issue", "view" | "list"] => true,
        [cli, "ask"]
        | [cli, "msg", "send" | "queue" | "next" | "history" | "withdraw"]
        | [cli, "tab", "list" | "status" | "read"]
        | [cli, "ws", "list" | "discover"]
        | [cli, "profile", "current" | "roles"] => *cli == crate::names::CLI,
        _ => false,
    }
}

/// Builds the measured Claude Code read-only `--settings` JSON object (#515).
pub fn claude_read_only_settings(
    worktree: &std::path::Path,
    control_socket: &std::path::Path,
) -> Value {
    json!({
        "sandbox": {
            "enabled": true,
            "autoAllowBashIfSandboxed": true,
            "failIfUnavailable": true,
            "allowUnsandboxedCommands": false,
            "filesystem": {
                "denyWrite": [worktree],
            },
            "network": {
                "allowUnixSockets": [control_socket],
            },
        }
    })
}

/// Merges optional `RUSTERM_CLAUDE_SETTINGS` JSON into the read-only sandbox
/// settings. Read-only `sandbox` keys always win and cannot be weakened; if
/// `base_json` is empty or invalid, returns `read_only` unchanged.
pub fn merge_claude_settings(base_json: &str, read_only: &Value) -> Value {
    let Ok(Value::Object(mut merged)) = serde_json::from_str::<Value>(base_json) else {
        return read_only.clone();
    };
    if let Some(ro_map) = read_only.as_object() {
        for (key, ro_val) in ro_map {
            if key == "sandbox" {
                if let (Some(Value::Object(existing)), Some(ro_sandbox)) =
                    (merged.get_mut("sandbox"), ro_val.as_object())
                {
                    for (sk, sv) in ro_sandbox {
                        existing.insert(sk.clone(), sv.clone());
                    }
                    continue;
                }
            }
            merged.insert(key.clone(), ro_val.clone());
        }
    }
    Value::Object(merged)
}

/// Resolves the effective `read_only` value for `(role, agent, writable)`.
/// Refuses `--writable` without `--role reviewer`, and refuses unsupported
/// reviewer agents without `--writable`.
pub fn read_only_for_agent(
    role: AgentRole,
    agent: &str,
    writable: bool,
) -> Result<Option<bool>, String> {
    if !role.enforces_read_only() {
        if writable {
            return Err("--writable can only be used with --role reviewer.".into());
        }
        return Ok(role.read_only_flag());
    }
    if writable {
        return Ok(Some(false));
    }
    let kind = AgentKind::parse(agent).ok_or_else(|| format!("unknown agent {agent:?}."))?;
    match read_only_support(kind) {
        ReadOnlySupport::Supported { .. } => Ok(Some(true)),
        ReadOnlySupport::Unsupported { reason } => Err(format!(
            "--role reviewer with {agent} is refused: {reason}. Choose another agent (for example --agent claude) or pass --writable (MCP: writable: true) if the user explicitly agreed to write access."
        )),
    }
}

/// Human-readable write-mode note for CLI text output.
pub const fn read_only_note_for(role: AgentRole, read_only: Option<bool>) -> Option<&'static str> {
    match (role, read_only) {
        (AgentRole::Reviewer, Some(true)) => Some("read_only: true"),
        (AgentRole::Reviewer, Some(false)) => Some("read_only: false; writable opt-in"),
        (AgentRole::Planner, Some(false)) => Some("read_only: false"),
        _ => None,
    }
}

/// Comma-separated agent names that currently support reliable read-only review.
pub fn read_only_supported_agents() -> &'static str {
    static TEXT: LazyLock<String> = LazyLock::new(|| {
        [AgentKind::Claude, AgentKind::Agy, AgentKind::Codex]
            .into_iter()
            .filter(|a| matches!(read_only_support(*a), ReadOnlySupport::Supported { .. }))
            .map(AgentKind::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    });
    TEXT.as_str()
}

/// Comma-separated agent names that currently do NOT support reliable read-only review.
pub fn read_only_unsupported_agents() -> &'static str {
    static TEXT: LazyLock<String> = LazyLock::new(|| {
        [AgentKind::Claude, AgentKind::Agy, AgentKind::Codex]
            .into_iter()
            .filter(|a| matches!(read_only_support(*a), ReadOnlySupport::Unsupported { .. }))
            .map(AgentKind::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    });
    TEXT.as_str()
}

/// Pipe-separated role names derived from [`AgentRole::ALL`].
pub fn names_pipe() -> &'static str {
    static TEXT: LazyLock<String> = LazyLock::new(|| AgentRole::NAMES.join("|"));
    TEXT.as_str()
}

/// Comma-separated role names derived from [`AgentRole::ALL`].
pub fn names_comma() -> &'static str {
    static TEXT: LazyLock<String> = LazyLock::new(|| AgentRole::NAMES.join(", "));
    TEXT.as_str()
}

/// Comma-separated role names that enforce read-only mode (#515).
pub fn read_only_pending_names() -> &'static str {
    static TEXT: LazyLock<String> = LazyLock::new(|| {
        AgentRole::ALL
            .iter()
            .filter(|r| r.enforces_read_only())
            .map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    });
    TEXT.as_str()
}

/// Error message for an unrecognized role name, derived from [`AgentRole::ALL`].
pub fn unknown_role_error(raw: &str) -> String {
    format!("unknown role {raw:?}. Supported: {}.", names_comma())
}

/// One role's raw `(agent, model, effort)` specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleSpec {
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Where a resolved role's baseline came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleSource {
    Default,
    Profile,
}

impl RoleSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Profile => "profile",
        }
    }
}

/// Explicit CLI or MCP override flags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleFlags {
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// The final role selection before catalog validation and launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRole {
    pub role: AgentRole,
    pub source: RoleSource,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// `Some(false)` for `reviewer` (until #515) and `planner` (writable role); `None` for other roles.
    pub read_only: Option<bool>,
}

/// Optional per-Profile role defaults saved in `workspaces.json` v2.
///
/// Raw JSON values are kept verbatim so unknown future roles, extra fields
/// inside role objects, invalid agent/model/effort strings, and non-object
/// values survive load/save round-trips without quarantining `workspaces.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RoleDefaults {
    #[default]
    Empty,
    Map(BTreeMap<String, Value>),
    Malformed(Value),
}

impl Serialize for RoleDefaults {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Empty => Map::<String, Value>::new().serialize(serializer),
            Self::Map(map) => map.serialize(serializer),
            Self::Malformed(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RoleDefaults {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match value {
            // An absent `roles` field uses `#[serde(default)]` (`Empty`).
            // An explicit `"roles": null` is preserved and warned as malformed.
            Value::Object(map) => {
                if map.is_empty() {
                    Ok(Self::Empty)
                } else {
                    Ok(Self::Map(map.into_iter().collect()))
                }
            }
            other => Ok(Self::Malformed(other)),
        }
    }
}

impl RoleDefaults {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Map(map) => map.is_empty(),
            Self::Malformed(_) => false,
        }
    }

    pub fn is_malformed(&self) -> bool {
        matches!(self, Self::Malformed(_))
    }

    pub fn raw_value(&self) -> Option<&Value> {
        match self {
            Self::Malformed(v) => Some(v),
            _ => None,
        }
    }

    /// Sets an override for `role` after verifying syntax via `agent_catalog`.
    /// Existing extra fields on that role object are preserved so future fields
    /// (for example auth bindings) are not silently dropped on edit.
    pub fn set(
        &mut self,
        role: AgentRole,
        agent: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), String> {
        if matches!(self, Self::Malformed(_)) {
            return Err(
                "profile role defaults are malformed (expected a JSON object); reset or repair workspaces.json first."
                    .into(),
            );
        }
        let kind = agent_catalog::check_syntax(agent, model, effort)?;
        let map = match self {
            Self::Map(map) => map,
            Self::Empty => {
                *self = Self::Map(BTreeMap::new());
                match self {
                    Self::Map(map) => map,
                    _ => unreachable!(),
                }
            }
            Self::Malformed(_) => unreachable!(),
        };
        let mut obj = map
            .get(role.as_str())
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        obj.insert("agent".to_owned(), Value::String(kind.as_str().to_owned()));
        match model {
            Some(m) => {
                obj.insert("model".to_owned(), Value::String(m.to_owned()));
            }
            None => {
                obj.remove("model");
            }
        }
        match effort {
            Some(e) => {
                obj.insert("effort".to_owned(), Value::String(e.to_owned()));
            }
            None => {
                obj.remove("effort");
            }
        }
        map.insert(role.as_str().to_owned(), Value::Object(obj));
        Ok(())
    }

    /// Removes the saved override for `role`, returning it to its built-in default.
    /// If the entire `roles` field was malformed (for example `null` or a string),
    /// clears it back to `Empty` so subsequent `set` calls work again.
    pub fn reset(&mut self, role: AgentRole) {
        match self {
            Self::Map(map) => {
                map.remove(role.as_str());
                if map.is_empty() {
                    *self = Self::Empty;
                }
            }
            Self::Malformed(_) => {
                *self = Self::Empty;
            }
            Self::Empty => {}
        }
    }

    /// Returns human-readable warnings for malformed or unrecognized saved entries.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        match self {
            Self::Empty => {}
            Self::Malformed(_) => {
                warnings.push("profile role defaults must be a JSON object.".to_owned());
            }
            Self::Map(map) => {
                for (name, value) in map {
                    if let Some(role) = AgentRole::parse(name) {
                        if let Some(obj) = value.as_object() {
                            warnings.extend(unknown_field_warnings(role, obj));
                        }
                        match parse_entry(role, value) {
                            Err(err) => warnings.push(err),
                            Ok(Some(spec)) => {
                                if let Err(err) = agent_catalog::check_syntax(
                                    &spec.agent,
                                    spec.model.as_deref(),
                                    spec.effort.as_deref(),
                                ) {
                                    warnings.push(format!("role '{}': {err}", role.as_str()));
                                }
                            }
                            Ok(None) => {}
                        }
                    } else {
                        warnings.push(format!("unrecognized role default '{name}' preserved."));
                    }
                }
            }
        }
        warnings
    }

    /// Read-only JSON description of all four roles for `profile.current`,
    /// `profile.list`, and `profile.roles`.
    pub fn describe(&self) -> Value {
        let mut out = Map::new();
        for role in AgentRole::ALL {
            let entry = match self {
                Self::Malformed(_) => json!({
                    "source": RoleSource::Profile.as_str(),
                    "invalid": true,
                    "warning": "profile role defaults must be a JSON object.",
                }),
                Self::Empty => describe_spec(role, RoleSource::Default, &role.default_spec(), None),
                Self::Map(map) => match map.get(role.as_str()) {
                    None => describe_spec(role, RoleSource::Default, &role.default_spec(), None),
                    Some(raw) => {
                        let extra_warnings = raw
                            .as_object()
                            .map(|obj| unknown_field_warnings(role, obj))
                            .unwrap_or_default();
                        match parse_entry(role, raw) {
                            Ok(None) => {
                                describe_spec(role, RoleSource::Default, &role.default_spec(), None)
                            }
                            Ok(Some(spec)) => {
                                let mut warns = extra_warnings;
                                if let Err(e) = agent_catalog::check_syntax(
                                    &spec.agent,
                                    spec.model.as_deref(),
                                    spec.effort.as_deref(),
                                ) {
                                    warns.push(format!("role '{}': {e}", role.as_str()));
                                }
                                let warning = (!warns.is_empty()).then(|| warns.join(" "));
                                describe_spec(role, RoleSource::Profile, &spec, warning)
                            }
                            Err(err) => {
                                let mut warns = extra_warnings;
                                warns.push(err);
                                let mut obj = Map::new();
                                obj.insert("source".into(), json!(RoleSource::Profile.as_str()));
                                obj.insert("invalid".into(), json!(true));
                                obj.insert("raw".into(), raw.clone());
                                obj.insert("warning".into(), json!(warns.join(" ")));
                                if let Some(ro) = role.read_only_flag() {
                                    obj.insert("read_only".into(), json!(ro));
                                }
                                Value::Object(obj)
                            }
                        }
                    }
                },
            };
            out.insert(role.as_str().to_owned(), entry);
        }
        Value::Object(out)
    }
}

fn insert_read_only_fields(obj: &mut Map<String, Value>, role: AgentRole, agent: Option<&str>) {
    if role == AgentRole::Reviewer {
        match agent.and_then(AgentKind::parse).map(read_only_support) {
            Some(ReadOnlySupport::Supported { measured_version }) => {
                obj.insert("read_only".into(), json!(true));
                obj.insert("read_only_supported".into(), json!(true));
                obj.insert("read_only_measured_version".into(), json!(measured_version));
            }
            Some(ReadOnlySupport::Unsupported { reason }) => {
                obj.insert("read_only".into(), json!(false));
                obj.insert("read_only_supported".into(), json!(false));
                obj.insert("read_only_reason".into(), json!(reason));
            }
            None => {
                obj.insert("read_only".into(), json!(false));
                obj.insert("read_only_supported".into(), json!(false));
            }
        }
        return;
    }
    if let Some(ro) = role.read_only_flag() {
        obj.insert("read_only".into(), json!(ro));
    }
}

fn describe_spec(
    role: AgentRole,
    source: RoleSource,
    spec: &RoleSpec,
    warning: Option<String>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("agent".into(), json!(spec.agent));
    if let Some(model) = &spec.model {
        obj.insert("model".into(), json!(model));
    }
    if let Some(effort) = &spec.effort {
        obj.insert("effort".into(), json!(effort));
    }
    obj.insert("source".into(), json!(source.as_str()));
    insert_read_only_fields(&mut obj, role, Some(&spec.agent));
    if let Some(w) = warning {
        obj.insert("warning".into(), json!(w));
    }
    Value::Object(obj)
}

fn optional_string_field(
    obj: &Map<String, Value>,
    key: &str,
    role: AgentRole,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.is_empty() {
                Err(format!(
                    "role '{}' field '{key}' cannot be empty.",
                    role.as_str()
                ))
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(_) => Err(format!(
            "role '{}' field '{key}' must be a string.",
            role.as_str()
        )),
    }
}

fn unknown_field_warnings(role: AgentRole, obj: &Map<String, Value>) -> Vec<String> {
    obj.keys()
        .filter(|k| !matches!(k.as_str(), "agent" | "model" | "effort"))
        .map(|k| {
            format!(
                "role '{}': unrecognized field '{k}' preserved.",
                role.as_str()
            )
        })
        .collect()
}

fn raw_agent_of(raw: &Value) -> Option<&str> {
    raw.get("agent").and_then(Value::as_str).or_else(|| {
        raw.get("raw")
            .and_then(|inner| inner.get("agent"))
            .and_then(Value::as_str)
    })
}

fn parse_entry(role: AgentRole, raw: &Value) -> Result<Option<RoleSpec>, String> {
    let Some(obj) = raw.as_object() else {
        return Err(format!(
            "role '{}' default must be a JSON object.",
            role.as_str()
        ));
    };
    if obj.is_empty() {
        return Ok(None);
    }
    let agent = optional_string_field(obj, "agent", role)?;
    let model = optional_string_field(obj, "model", role)?;
    let effort = optional_string_field(obj, "effort", role)?;
    match (agent, model, effort) {
        (None, _, _) => Err(format!(
            "role '{}' default is missing 'agent'.",
            role.as_str()
        )),
        (Some(agent), model, effort) => Ok(Some(RoleSpec {
            agent,
            model,
            effort,
        })),
    }
}

fn resolved_read_only(role: AgentRole, agent: &str) -> Option<bool> {
    if role == AgentRole::Reviewer {
        return Some(matches!(
            AgentKind::parse(agent).map(read_only_support),
            Some(ReadOnlySupport::Supported { .. })
        ));
    }
    role.read_only_flag()
}

fn apply_flags(
    role: AgentRole,
    source: RoleSource,
    base: RoleSpec,
    flags: &RoleFlags,
) -> ResolvedRole {
    let (agent, model, effort) = match &flags.agent {
        Some(flag_agent) if flag_agent != &base.agent => {
            // Changing `--agent` drops the role's prior model and effort.
            (
                flag_agent.clone(),
                flags.model.clone(),
                flags.effort.clone(),
            )
        }
        Some(flag_agent) => (
            flag_agent.clone(),
            flags.model.clone().or(base.model),
            flags.effort.clone().or(base.effort),
        ),
        None => (
            base.agent,
            flags.model.clone().or(base.model),
            flags.effort.clone().or(base.effort),
        ),
    };
    let read_only = resolved_read_only(role, &agent);
    ResolvedRole {
        role,
        source,
        agent,
        model,
        effort,
        read_only,
    }
}

/// Resolves `role` from saved `RoleDefaults` and explicit CLI/MCP `flags`.
///
/// Precedence: `flags` > Profile defaults > built-in defaults.
/// Overriding `--agent` to a different agent drops the role's prior model and
/// effort. Invalid or malformed saved entries stop with an error instead of
/// silently substituting another agent.
pub fn resolve_role(
    defaults: &RoleDefaults,
    role: AgentRole,
    flags: &RoleFlags,
) -> Result<ResolvedRole, String> {
    let (source, base) = match defaults {
        RoleDefaults::Empty => (RoleSource::Default, role.default_spec()),
        RoleDefaults::Malformed(_) => {
            return Err("profile role defaults are malformed (expected a JSON object).".into());
        }
        RoleDefaults::Map(map) => match map.get(role.as_str()) {
            None => (RoleSource::Default, role.default_spec()),
            Some(raw) => match parse_entry(role, raw) {
                Ok(None) => (RoleSource::Default, role.default_spec()),
                Ok(Some(spec)) => (RoleSource::Profile, spec),
                Err(err) => {
                    if let Some(flag_agent) = &flags.agent {
                        // Only drop a broken entry when switching to a *different* agent.
                        // Keeping the same agent must report the error rather than drop fields.
                        if raw_agent_of(raw) != Some(flag_agent.as_str()) {
                            return Ok(ResolvedRole {
                                role,
                                source: RoleSource::Profile,
                                agent: flag_agent.clone(),
                                model: flags.model.clone(),
                                effort: flags.effort.clone(),
                                read_only: resolved_read_only(role, flag_agent),
                            });
                        }
                    }
                    return Err(err);
                }
            },
        },
    };
    Ok(apply_flags(role, source, base, flags))
}

/// Resolves `role` from a `profile.current` JSON reply. Older windows without a
/// `roles` field fall back cleanly to built-in defaults.
pub fn resolve_from_profile_json(
    role: AgentRole,
    profile_reply: &Value,
    flags: &RoleFlags,
) -> Result<ResolvedRole, String> {
    let Some(roles_val) = profile_reply.get("roles") else {
        return resolve_role(&RoleDefaults::Empty, role, flags);
    };
    if !roles_val.is_object() {
        return Err("profile role defaults are malformed (expected a JSON object).".into());
    }
    if profile_reply.get("roles_raw").is_some() {
        return Err("profile role defaults are malformed (expected a JSON object).".into());
    }
    let Some(entry) = roles_val.get(role.as_str()) else {
        return resolve_role(&RoleDefaults::Empty, role, flags);
    };
    if entry.get("invalid").and_then(Value::as_bool) == Some(true) {
        if let Some(flag_agent) = &flags.agent {
            if raw_agent_of(entry) != Some(flag_agent.as_str()) {
                return Ok(ResolvedRole {
                    role,
                    source: RoleSource::Profile,
                    agent: flag_agent.clone(),
                    model: flags.model.clone(),
                    effort: flags.effort.clone(),
                    read_only: resolved_read_only(role, flag_agent),
                });
            }
        }
        let msg = entry
            .get("warning")
            .and_then(Value::as_str)
            .unwrap_or("saved role default is invalid.");
        return Err(msg.to_owned());
    }
    let source = match entry.get("source").and_then(Value::as_str) {
        Some("profile") => RoleSource::Profile,
        _ => RoleSource::Default,
    };
    let spec = match parse_entry(role, entry) {
        Ok(Some(spec)) => spec,
        Ok(None) => role.default_spec(),
        Err(err) => {
            if let Some(flag_agent) = &flags.agent {
                if raw_agent_of(entry) != Some(flag_agent.as_str()) {
                    return Ok(ResolvedRole {
                        role,
                        source,
                        agent: flag_agent.clone(),
                        model: flags.model.clone(),
                        effort: flags.effort.clone(),
                        read_only: resolved_read_only(role, flag_agent),
                    });
                }
            }
            return Err(err);
        }
    };
    Ok(apply_flags(role, source, spec, flags))
}

/// Informational queuing warning for Codex `persistent` effort (#510).
/// Validation itself stays strictly unified in [`agent_catalog`].
pub fn persistent_warning(agent: &str, effort: Option<&str>) -> Option<String> {
    if AgentKind::parse(agent) == Some(AgentKind::Codex) && effort == Some("persistent") {
        Some(
            "codex effort 'persistent' can stay busy for a long time; messages sent to this tab will queue (#510)."
                .to_owned(),
        )
    } else {
        None
    }
}
