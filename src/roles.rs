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

/// Short list of `decision = "allow"` prefixes permitted in Codex `.rules`
/// files when launching a read-only reviewer (#515, #578).
///
/// Matches the owner-approved 27-entry Codex list from #578 (nothing more and
/// nothing less). A rule passes when it is the same as or narrower than an
/// entry (for example `rusterm msg send` passes under `rusterm msg`); wider
/// rules such as `rusterm`, `gh`, or `gh pr` are refused. Rule 12 still guards
/// against mutating control-socket calls from a read-only tab.
pub const CODEX_READ_ONLY_ALLOW_PREFIXES: &[&[&str]] = &[
    // rusterm (12)
    &[crate::names::CLI, "msg"],
    &[crate::names::CLI, "ask"],
    &[crate::names::CLI, "help"],
    &[crate::names::CLI, "inside"],
    &[crate::names::CLI, "agent", "models"],
    &[crate::names::CLI, "tab", "list"],
    &[crate::names::CLI, "tab", "status"],
    &[crate::names::CLI, "tab", "read"],
    &[crate::names::CLI, "tab", "wait"],
    &[crate::names::CLI, "ws", "list"],
    &[crate::names::CLI, "ws", "discover"],
    &[crate::names::CLI, "profile", "current"],
    // gh (15)
    &["gh", "pr", "view"],
    &["gh", "pr", "list"],
    &["gh", "pr", "diff"],
    &["gh", "pr", "checks"],
    &["gh", "pr", "status"],
    &["gh", "issue", "view"],
    &["gh", "issue", "list"],
    &["gh", "issue", "status"],
    &["gh", "run", "view"],
    &["gh", "run", "list"],
    &["gh", "run", "watch"],
    &["gh", "search"],
    &["gh", "release", "list"],
    &["gh", "release", "view"],
    &["gh", "repo", "view"],
];

/// Tools exposed through Codex's per-session read-only MCP server: messages,
/// questions, and reading tabs — never tools that start programs or type into
/// tabs (#515, A10).
pub const CODEX_READ_ONLY_MCP_TOOLS: &[&str] = &[
    concat!(crate::names::cli!(), "_send_message"),
    concat!(crate::names::cli!(), "_message_history"),
    concat!(crate::names::cli!(), "_ask_user"),
    concat!(crate::names::cli!(), "_list_tabs"),
    concat!(crate::names::cli!(), "_tab_status"),
    concat!(crate::names::cli!(), "_read_screen"),
];

/// Default system-level Codex rules directory on Unix.
pub const CODEX_SYSTEM_RULES_DIR: &str = "/etc/codex/rules";

/// Builds the measured Codex A10 per-session MCP `-c` arguments under a
/// dedicated server name (`rusterm_reviewer`) so single-key `-c` overrides do
/// not merge with a user's `[mcp_servers.rusterm]` in `config.toml` (#515).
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
    let srv = format!("{}_reviewer", crate::names::CLI);
    let sock_var = crate::names::var!("SOCKET");
    let enabled = CODEX_READ_ONLY_MCP_TOOLS
        .iter()
        .map(|t| toml_basic_string(t))
        .collect::<Vec<_>>()
        .join(", ");
    let mut args = vec![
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
        format!("mcp_servers.{srv}.enabled_tools=[{enabled}]"),
    ];
    for tool in CODEX_READ_ONLY_MCP_TOOLS {
        args.push("-c".to_owned());
        args.push(format!(
            "mcp_servers.{srv}.tools.{tool}.approval_mode=\"approve\""
        ));
    }
    Ok(args)
}

/// Returns project directories from `start` up to the first ancestor holding
/// `.git` (or only `start` if no `.git` marker is found).
pub fn codex_project_dirs(start: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = Some(start);
    let mut found_root = false;
    while let Some(dir) = cur {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            found_root = true;
            break;
        }
        cur = dir.parent();
    }
    if !found_root {
        dirs.truncate(1);
    }
    dirs
}

/// Checks `$CODEX_HOME/rules/*.rules` and `/etc/codex/rules/*.rules` for any
/// rule that allows commands outside Codex's sandbox and is not on
/// [`CODEX_READ_ONLY_ALLOW_PREFIXES`].
pub fn codex_rules_refusal(codex_home: &std::path::Path) -> Option<String> {
    codex_rules_refusal_in(
        Some(codex_home),
        &[],
        Some(std::path::Path::new(CODEX_SYSTEM_RULES_DIR)),
    )
}

/// Checks user (`$CODEX_HOME/rules`), project (`<dir>/.codex/rules`), and
/// system (`/etc/codex/rules`) rule directories strictly. Every `allow` rule
/// (including rules that omit `decision`) must match
/// [`CODEX_READ_ONLY_ALLOW_PREFIXES`]. Symlinks, unreadable files, and
/// non-literal/computed statements are refused without printing rule text.
pub fn codex_rules_refusal_in(
    codex_home: Option<&std::path::Path>,
    project_dirs: &[std::path::PathBuf],
    system_rules_dir: Option<&std::path::Path>,
) -> Option<String> {
    let mut rules_dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Some(home) = codex_home {
        rules_dirs.push(home.join("rules"));
    }
    for dir in project_dirs {
        rules_dirs.push(dir.join(".codex").join("rules"));
    }
    if let Some(sys) = system_rules_dir {
        rules_dirs.push(sys.to_path_buf());
    }
    for rules_dir in rules_dirs {
        if let Some(reason) = check_codex_rules_dir(&rules_dir) {
            return Some(reason);
        }
    }
    None
}

fn codex_rules_remediation(is_managed: bool) -> String {
    let cli = crate::names::CLI;
    if is_managed {
        format!(
            "Run `{cli} setup permission` again, remove the rule, choose another agent (for example --agent claude), or pass --writable (MCP: writable: true) if the user explicitly agreed to write access."
        )
    } else {
        "Remove the rule, choose another agent (for example --agent claude), or pass --writable (MCP: writable: true) if the user explicitly agreed to write access.".to_owned()
    }
}

fn is_managed_codex_rules_file(path: &std::path::Path, text: Option<&str>) -> bool {
    let managed_name = format!("{}.rules", crate::names::CLI);
    if path.file_name().and_then(|s| s.to_str()) == Some(managed_name.as_str()) {
        return true;
    }
    let header = format!("# Managed by {} setup permission", crate::names::CLI);
    text.is_some_and(|body| body.lines().next().is_some_and(|l| l.starts_with(&header)))
}

fn check_codex_rules_dir(rules_dir: &std::path::Path) -> Option<String> {
    let meta = match std::fs::symlink_metadata(rules_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            return Some(format!(
                "--role reviewer with codex is refused: cannot inspect Codex rules folder {}: {err}. {}",
                rules_dir.display(),
                codex_rules_remediation(false)
            ));
        }
    };
    if meta.file_type().is_symlink() {
        return Some(format!(
            "--role reviewer with codex is refused: Codex rules folder {} is a symlink and cannot be trusted as read-only. {}",
            rules_dir.display(),
            codex_rules_remediation(false)
        ));
    }
    if !meta.is_dir() {
        return Some(format!(
            "--role reviewer with codex is refused: Codex rules path {} is not a directory. {}",
            rules_dir.display(),
            codex_rules_remediation(false)
        ));
    }
    let entries = match std::fs::read_dir(rules_dir) {
        Ok(entries) => entries,
        Err(err) => {
            return Some(format!(
                "--role reviewer with codex is refused: cannot read Codex rules folder {}: {err}. {}",
                rules_dir.display(),
                codex_rules_remediation(false)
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
                    "--role reviewer with codex is refused: cannot list Codex rules folder {}: {err}. {}",
                    rules_dir.display(),
                    codex_rules_remediation(false)
                ));
            }
        }
    }
    paths.sort();
    for path in paths {
        let managed_by_name = is_managed_codex_rules_file(&path, None);
        let fmeta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                return Some(format!(
                    "--role reviewer with codex is refused: cannot inspect Codex rules file {}: {err}. {}",
                    path.display(),
                    codex_rules_remediation(managed_by_name)
                ));
            }
        };
        if fmeta.file_type().is_symlink() {
            return Some(format!(
                "--role reviewer with codex is refused: Codex rules file {} is a symlink and cannot be trusted as read-only. {}",
                path.display(),
                codex_rules_remediation(managed_by_name)
            ));
        }
        if !fmeta.is_file() {
            return Some(format!(
                "--role reviewer with codex is refused: Codex rules path {} is not a regular file. {}",
                path.display(),
                codex_rules_remediation(managed_by_name)
            ));
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                return Some(format!(
                    "--role reviewer with codex is refused: cannot read Codex rules file {}: {err}. {}",
                    path.display(),
                    codex_rules_remediation(managed_by_name)
                ));
            }
        };
        let is_managed = is_managed_codex_rules_file(&path, Some(&text));
        let blocked = count_disallowed_codex_rules(&text);
        if blocked > 0 {
            let noun = if blocked == 1 { "rule" } else { "rules" };
            return Some(format!(
                "--role reviewer with codex is refused: Codex rules file {} has {blocked} {noun} not allowed for a read-only reviewer (an allow rule in Codex runs outside the sandbox, and Codex has no flag to skip rule files; docs/agents.md). {}",
                path.display(),
                codex_rules_remediation(is_managed)
            ));
        }
    }
    None
}

/// Strictly parses a Codex `.rules` file accepting only comments, blank lines,
/// and whole literal `prefix_rule(...)` calls. Returns the count of rules
/// that are not on [`CODEX_READ_ONLY_ALLOW_PREFIXES`] (including omitted
/// `decision`, which defaults to `"allow"`) or unparseable/computed constructs.
/// Never returns rule text.
fn count_disallowed_codex_rules(text: &str) -> usize {
    let input = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut p = RulesParser { s: input, pos: 0 };
    let mut blocked = 0usize;
    loop {
        p.skip_ws_and_comments();
        if p.eof() {
            break;
        }
        let Some(ident) = p.parse_ident() else {
            return blocked + 1;
        };
        if ident != "prefix_rule" {
            return blocked + 1;
        }
        p.skip_ws_and_comments();
        if !p.consume_char('(') {
            return blocked + 1;
        }
        match p.parse_prefix_rule_args() {
            Ok(Some(rule)) => {
                let allows = matches!(rule.decision.as_deref(), None | Some("allow"));
                if allows {
                    if !is_safe_read_only_codex_prefix(&rule.pattern) {
                        blocked += 1;
                    }
                } else if !matches!(rule.decision.as_deref(), Some("prompt") | Some("forbidden")) {
                    blocked += 1;
                }
            }
            Ok(None) | Err(()) => return blocked + 1,
        }
        p.skip_ws_and_comments();
        let _ = p.consume_char(';');
    }
    blocked
}

struct ParsedPrefixRule {
    pattern: Vec<String>,
    decision: Option<String>,
}

struct RulesParser<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> RulesParser<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }

    fn eof(&self) -> bool {
        self.pos >= self.s.len()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn consume_char(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(ch) if ch.is_whitespace() => {
                    self.pos += ch.len_utf8();
                }
                Some('#') => {
                    if let Some(nl) = self.rest().find('\n') {
                        self.pos += nl + 1;
                    } else {
                        self.pos = self.s.len();
                    }
                }
                _ => break,
            }
        }
    }

    fn parse_ident(&mut self) -> Option<&'a str> {
        let start = self.pos;
        let mut chars = self.rest().char_indices();
        let (_, first) = chars.next()?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return None;
        }
        let mut end = first.len_utf8();
        for (idx, ch) in chars {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        self.pos = start + end;
        Some(&self.s[start..self.pos])
    }

    fn parse_string_literal(&mut self) -> Result<String, ()> {
        let quote = self.peek().filter(|&c| c == '"' || c == '\'').ok_or(())?;
        // Reject triple-quoted strings to keep parsing simple and strict.
        if self
            .rest()
            .starts_with(if quote == '"' { "\"\"\"" } else { "'''" })
        {
            return Err(());
        }
        self.pos += quote.len_utf8();
        let mut out = String::new();
        let mut escaped = false;
        while let Some(ch) = self.peek() {
            self.pos += ch.len_utf8();
            if escaped {
                let mapped = match ch {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    '\\' => '\\',
                    '"' => '"',
                    '\'' => '\'',
                    _ => return Err(()),
                };
                out.push(mapped);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                return Ok(out);
            } else if ch == '\n' || ch == '\r' {
                return Err(());
            } else {
                out.push(ch);
            }
        }
        Err(())
    }

    fn parse_string_list(&mut self) -> Result<Vec<String>, ()> {
        if !self.consume_char('[') {
            return Err(());
        }
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(']') {
                return Ok(items);
            }
            items.push(self.parse_string_literal()?);
            self.skip_ws_and_comments();
            if self.consume_char(',') {
                continue;
            }
            if self.consume_char(']') {
                return Ok(items);
            }
            return Err(());
        }
    }

    fn skip_example_list(&mut self) -> Result<(), ()> {
        if !self.consume_char('[') {
            return Err(());
        }
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(']') {
                return Ok(());
            }
            if self.peek() == Some('[') {
                let _ = self.parse_string_list()?;
            } else {
                let _ = self.parse_string_literal()?;
            }
            self.skip_ws_and_comments();
            if self.consume_char(',') {
                continue;
            }
            if self.consume_char(']') {
                return Ok(());
            }
            return Err(());
        }
    }

    fn parse_prefix_rule_args(&mut self) -> Result<Option<ParsedPrefixRule>, ()> {
        let mut pattern: Option<Vec<String>> = None;
        let mut decision: Option<String> = None;
        let mut seen_justification = false;
        let mut seen_match = false;
        let mut seen_not_match = false;
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(')') {
                let Some(pattern) = pattern.filter(|v| !v.is_empty()) else {
                    return Ok(None);
                };
                return Ok(Some(ParsedPrefixRule { pattern, decision }));
            }
            let key = self.parse_ident().ok_or(())?;
            self.skip_ws_and_comments();
            if !self.consume_char('=') {
                return Err(());
            }
            self.skip_ws_and_comments();
            match key {
                "pattern" => {
                    if pattern.is_some() {
                        return Err(());
                    }
                    pattern = Some(self.parse_string_list()?);
                }
                "decision" => {
                    if decision.is_some() {
                        return Err(());
                    }
                    decision = Some(self.parse_string_literal()?);
                }
                "justification" => {
                    if seen_justification {
                        return Err(());
                    }
                    let _ = self.parse_string_literal()?;
                    seen_justification = true;
                }
                "match" => {
                    if seen_match {
                        return Err(());
                    }
                    self.skip_example_list()?;
                    seen_match = true;
                }
                "not_match" => {
                    if seen_not_match {
                        return Err(());
                    }
                    self.skip_example_list()?;
                    seen_not_match = true;
                }
                _ => return Err(()),
            }
            self.skip_ws_and_comments();
            if self.consume_char(',') {
                continue;
            }
            if self.consume_char(')') {
                let Some(pattern) = pattern.filter(|v| !v.is_empty()) else {
                    return Ok(None);
                };
                return Ok(Some(ParsedPrefixRule { pattern, decision }));
            }
            return Err(());
        }
    }
}

fn is_safe_read_only_codex_prefix(tokens: &[String]) -> bool {
    CODEX_READ_ONLY_ALLOW_PREFIXES.iter().any(|allowed| {
        tokens.len() >= allowed.len()
            && allowed
                .iter()
                .zip(tokens.iter())
                .all(|(a, b)| *a == b.as_str())
    })
}

/// Builds the measured Claude Code read-only `--settings` JSON object (#515).
///
/// Includes the three measured read-only `gh` commands in both
/// `sandbox.excludedCommands` and `permissions.allow` (`docs/agents.md`);
/// `gh pr comment`, pipes, chained commands, and writes stay in the sandbox.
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
            "excludedCommands": [
                "gh pr view *",
                "gh pr diff *",
                "gh pr checks *",
            ],
            "filesystem": {
                "denyWrite": [worktree],
            },
            "network": {
                "allowUnixSockets": [control_socket],
            },
        },
        "permissions": {
            "allow": [
                "Bash(gh pr view *)",
                "Bash(gh pr diff *)",
                "Bash(gh pr checks *)",
            ],
        },
    })
}

/// Merges optional `RUSTERM_CLAUDE_SETTINGS` JSON into the read-only sandbox
/// settings. Read-only `sandbox` keys (including `excludedCommands`) always win
/// and cannot be weakened; `permissions.allow` keeps existing entries and
/// appends required read-only `gh` rules without duplicates. If `base_json` is
/// empty or invalid, returns `read_only` unchanged.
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
            } else if key == "permissions" {
                if let (Some(Value::Object(existing)), Some(ro_perms)) =
                    (merged.get_mut("permissions"), ro_val.as_object())
                {
                    for (pk, pv) in ro_perms {
                        if pk == "allow" {
                            if let (Some(Value::Array(allow)), Some(ro_allow)) =
                                (existing.get_mut("allow"), pv.as_array())
                            {
                                for item in ro_allow {
                                    if !allow.iter().any(|x| x == item) {
                                        allow.push(item.clone());
                                    }
                                }
                                continue;
                            }
                        }
                        existing.insert(pk.clone(), pv.clone());
                    }
                    continue;
                }
            }
            merged.insert(key.clone(), ro_val.clone());
        }
    }
    Value::Object(merged)
}

/// Extracts the first `MAJOR.MINOR.PATCH` triple from an agent `--version`
/// string (for example `"2.1.358 (Claude Code)"` or `"codex-cli 0.180.0"`).
pub fn parse_agent_version(raw: &str) -> Option<(u64, u64, u64)> {
    for word in raw.split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-') {
        let trimmed = word.trim_start_matches(['v', 'V']);
        let core = trimmed.split('-').next().unwrap_or(trimmed);
        let mut parts = core.split('.');
        let (Some(maj), Some(min), Some(pat)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        if let (Ok(maj), Ok(min), Ok(pat)) =
            (maj.parse::<u64>(), min.parse::<u64>(), pat.parse::<u64>())
        {
            return Some((maj, min, pat));
        }
    }
    None
}

/// Checks whether `raw_output` from `<agent> --version` is inside the accepted
/// read-only range (`>= measured_version, < major + 1`) (#515, Rule 5).
/// Newer versions in the same major line are assumed compatible and are not
/// individually measured.
pub fn check_read_only_version(
    agent: AgentKind,
    raw_output: &str,
) -> Result<(u64, u64, u64), String> {
    let ReadOnlySupport::Supported { measured_version } = read_only_support(agent) else {
        return Err(format!(
            "--role reviewer with {} is refused: no reliable read-only mode is recorded. Choose another agent or pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
            agent.as_str()
        ));
    };
    let Some(min_ver @ (m_maj, _, _)) = parse_agent_version(measured_version) else {
        return Err(format!(
            "--role reviewer with {} is refused: invalid measured version {measured_version:?} in table. Pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
            agent.as_str()
        ));
    };
    let next_major = m_maj + 1;
    let name = agent.as_str();
    let Some(found @ (maj, min, pat)) = parse_agent_version(raw_output) else {
        return Err(format!(
            "--role reviewer with {name} is refused: could not read version from `{name} --version` (accepted: >= {measured_version}, < {next_major}). Choose another agent or pass --writable (MCP: writable: true) if the user explicitly agreed to write access."
        ));
    };
    if maj != m_maj || found < min_ver {
        return Err(format!(
            "--role reviewer with {name} is refused: version {maj}.{min}.{pat} is outside the accepted range (>= {measured_version}, < {next_major}). Choose another agent or pass --writable (MCP: writable: true) if the user explicitly agreed to write access."
        ));
    }
    Ok(found)
}

/// Access decision for a control-socket method called from a read-only tab
/// (#515, Rule 12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnlyAccess {
    /// Allowed unconditionally for a read-only tab (reads, messages, questions).
    Allowed,
    /// Allowed only when the request performs no mutation (checked by method).
    AllowedIfReadOnly,
    /// Refused for a read-only tab (starts programs, types, or mutates state).
    Refused,
}

/// Complete allow/refuse table for every control-socket method (#515, Rule 12).
/// A test checks that every method dispatched by `src/lib.rs` appears here so a
/// newly added method cannot be forgotten.
pub const CONTROL_METHODS_READ_ONLY_TABLE: &[(&str, ReadOnlyAccess)] = &[
    // --- Allowed: read-only, messages, questions ---
    ("profile.current", ReadOnlyAccess::Allowed),
    ("profile.list", ReadOnlyAccess::Allowed),
    ("profile.roles", ReadOnlyAccess::AllowedIfReadOnly),
    ("config.auto_nudge", ReadOnlyAccess::AllowedIfReadOnly),
    ("workspace.list", ReadOnlyAccess::Allowed),
    ("workspace.discover", ReadOnlyAccess::Allowed),
    ("tab.list", ReadOnlyAccess::Allowed),
    ("tab.closed", ReadOnlyAccess::Allowed),
    ("tab.status", ReadOnlyAccess::Allowed),
    ("tab.read", ReadOnlyAccess::Allowed),
    ("tab.wait", ReadOnlyAccess::Allowed),
    ("msg.send", ReadOnlyAccess::Allowed),
    ("msg.history", ReadOnlyAccess::Allowed),
    ("msg.queue", ReadOnlyAccess::Allowed),
    ("msg.next", ReadOnlyAccess::Allowed),
    ("msg.withdraw", ReadOnlyAccess::Allowed),
    ("ask.user", ReadOnlyAccess::Allowed),
    ("ask.left", ReadOnlyAccess::Allowed),
    ("ask.sent", ReadOnlyAccess::Allowed),
    // --- Refused: starts programs, types into tabs, or changes state ---
    ("tab.open", ReadOnlyAccess::Refused),
    ("tab.send", ReadOnlyAccess::Refused),
    ("tab.close", ReadOnlyAccess::Refused),
    ("tab.reopen", ReadOnlyAccess::Refused),
    ("tab.focus", ReadOnlyAccess::Refused),
    ("tab.pin", ReadOnlyAccess::Refused),
    ("tab.rename", ReadOnlyAccess::Refused),
    ("tab.move", ReadOnlyAccess::Refused),
    ("tab.sort", ReadOnlyAccess::Refused),
    ("tab.auto_nudge", ReadOnlyAccess::Refused),
    ("workspace.create", ReadOnlyAccess::Refused),
    ("workspace.update", ReadOnlyAccess::Refused),
    ("workspace.select", ReadOnlyAccess::Refused),
    ("workspace.pin", ReadOnlyAccess::Refused),
    ("workspace.move", ReadOnlyAccess::Refused),
    ("workspace.sort", ReadOnlyAccess::Refused),
    ("profile.select", ReadOnlyAccess::Refused),
    ("tty.run", ReadOnlyAccess::Refused),
    ("app.restart", ReadOnlyAccess::Refused),
];

/// Single guard checking whether a read-only tab may call `method` with
/// `params` (#515, Rule 12). Unknown methods are refused fail-closed.
///
/// Until #446 authenticates the caller tab from the OS connection, callers pass
/// `_caller`; this guards against mistakes and is not a security boundary.
pub fn check_read_only_caller_method(method: &str, params: &Value) -> Result<(), String> {
    let access = CONTROL_METHODS_READ_ONLY_TABLE
        .iter()
        .find_map(|(name, acc)| (*name == method).then_some(*acc))
        .unwrap_or(ReadOnlyAccess::Refused);
    let allowed = match access {
        ReadOnlyAccess::Allowed => true,
        ReadOnlyAccess::AllowedIfReadOnly => match method {
            "profile.roles" => params.get("action").is_none_or(Value::is_null),
            "config.auto_nudge" => params.get("enabled").is_none_or(Value::is_null),
            _ => false,
        },
        ReadOnlyAccess::Refused => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(format!(
            "read-only tab cannot run {method}: read-only reviewers can send messages, ask questions, and read tabs, but cannot start programs, type into tabs, or change window state (#515)."
        ))
    }
}

/// Quotes one argument safely for a POSIX shell line using single quotes.
pub fn shell_quote_single(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', r"'\''"))
}

/// Returns the Claude Code read-only resume flags referencing `settings_file`
/// (`--permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings '<file>'`).
/// Used by both automatic restart (`src/resume_once.rs`) and manual resume
/// (`src/start_claude.rs`) so they cannot drift apart (#515, Rules 6 and 8).
pub fn claude_read_only_resume_args(settings_file: &std::path::Path) -> String {
    let quoted = shell_quote_single(&settings_file.to_string_lossy());
    format!("--permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings {quoted}")
}

/// Runs `<program> --version` with a 5-second timeout and null stdin (#515,
/// Rule 5). Shared by `wt new`, `tab open`, `wt exec`, and resume paths.
pub fn probe_program_version(
    program: &std::path::Path,
    path_env: Option<&std::ffi::OsStr>,
    extra_env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(program);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = path_env {
        cmd.env("PATH", path);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|err| {
        format!(
            "--role reviewer refused: cannot run `{} --version`: {err}. Pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
            program.display()
        )
    })?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = out.read_to_end(&mut stdout);
                }
                if let Some(mut err) = child.stderr.take() {
                    let _ = err.read_to_end(&mut stderr);
                }
                if !status.success() {
                    return Err(format!(
                        "--role reviewer refused: `{} --version` exited with {status}. Pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
                        program.display()
                    ));
                }
                return Ok(format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&stdout),
                    String::from_utf8_lossy(&stderr)
                ));
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "--role reviewer refused: `{} --version` timed out. Pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
                        program.display()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(err) => {
                return Err(format!(
                    "--role reviewer refused: failed waiting for `{} --version`: {err}. Pass --writable (MCP: writable: true) if the user explicitly agreed to write access.",
                    program.display()
                ));
            }
        }
    }
}

/// Resolves and verifies the `--settings` file path for resuming a Claude Code
/// tab. When `read_only` is `true`, also checks the actual `claude` binary
/// version (`>= 2.1.358, < 3`) and fails closed on any error so a read-only
/// conversation never resumes weaker or writable (#515, Rules 5 and 6).
pub fn resolve_claude_read_only_settings(
    read_only: bool,
    folder: Option<&std::path::Path>,
    data_dir: Option<&std::path::Path>,
    control_socket: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, String> {
    if !read_only {
        return Ok(None);
    }
    let folder = folder.ok_or("read-only tab has no working folder for denyWrite")?;
    let data_dir = data_dir.ok_or("no channel data folder for read-only settings file")?;
    write_claude_read_only_settings_file(data_dir, folder, control_socket).map(Some)
}

/// Full read-only resume check for Claude Code: verifies the actual executable
/// version against Rule 5 before returning the `0600` settings file path.
pub fn resolve_claude_read_only_resume(
    read_only: bool,
    folder: Option<&std::path::Path>,
    data_dir: Option<&std::path::Path>,
    control_socket: &std::path::Path,
    auth_source: Option<&str>,
) -> Result<Option<std::path::PathBuf>, String> {
    let path_env = std::env::var_os("PATH");
    resolve_claude_read_only_resume_with_path(
        read_only,
        folder,
        data_dir,
        control_socket,
        auth_source,
        path_env.as_deref(),
    )
}

pub(crate) fn resolve_claude_read_only_resume_with_path(
    read_only: bool,
    folder: Option<&std::path::Path>,
    data_dir: Option<&std::path::Path>,
    control_socket: &std::path::Path,
    auth_source: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
) -> Result<Option<std::path::PathBuf>, String> {
    if !read_only {
        return Ok(None);
    }
    let program = if auth_source.is_some_and(|s| s != "native") {
        crate::auth::binary()?
    } else {
        agent_catalog::lookup_program("claude", path_env, auth_source, None)
            .ok_or("claude is not installed (not found in PATH)")?
    };
    let output = probe_program_version(&program, path_env, &[])?;
    check_read_only_version(AgentKind::Claude, &output)?;
    resolve_claude_read_only_settings(true, folder, data_dir, control_socket)
}

/// Writes the Claude Code read-only `--settings` JSON into the channel's data
/// folder (`<data_dir>/read-only/<hash>.json`, mode `0600`) so a resumed tab's
/// typed line stays short and safe without touching user or agent settings
/// (#515, Rule 8).
pub fn write_claude_read_only_settings_file(
    data_dir: &std::path::Path,
    worktree: &std::path::Path,
    control_socket: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let settings = claude_read_only_settings(worktree, control_socket);
    let bytes = serde_json::to_vec(&settings).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let dir = data_dir.join("read-only");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(format!("{}.json", &digest[..24]));
    let tmp = dir.join(format!(".{}.{}.tmp", &digest[..12], std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {err}", tmp.display()));
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot replace {}: {e}", path.display())
    })?;
    Ok(path)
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
