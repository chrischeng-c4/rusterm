//! `rusterm setup permission`: writes one shared permission policy for Claude
//! Code, `agy`, and Codex on explicit user confirmation (#546).
//!
//! See `docs/setup-permission.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::names::{var, CLI};

/// Maximum file size read or modified for an agent configuration file (1 MiB).
const MAX_FILE_BYTES: u64 = 1 << 20;

const CODEX_HEADER: &str = "# Managed by rusterm setup permission (#546).";

/// Environment variables that indicate the command was started inside an agent.
const CLAUDE_ENV_VARS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_PID",
];

const AGY_ENV_VARS: &[&str] = &[
    "ANTIGRAVITY_AGENT",
    "ANTIGRAVITY_CONVERSATION_ID",
    "ANTIGRAVITY_TRAJECTORY_ID",
    "ANTIGRAVITY_ROOT_CONVERSATION_ID",
    "ANTIGRAVITY_AGENTAPI_EXE",
    "ANTIGRAVITY_CSRF_TOKEN",
    "ANTIGRAVITY_LS_ADDRESS",
];

/// Codex env markers are inferred from Codex conventions (not yet observed live).
const CODEX_ENV_VARS: &[&str] = &[
    "CODEX_THREAD_ID",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
    "CODEX_CI",
];

const AGENT_BINARIES: &[&str] = &["claude", "agy", "antigravity", "codex"];

/// Known limits stated in both human and JSON output (`docs/setup-permission.md`).
pub const KNOWN_LIMITS: &[&str] = &[
    "An allowed command of Codex runs outside of its sandbox.",
    "agy and Codex compare the start of a command, so `git push origin x --force` is not caught.",
    "`rusterm tty` and `rusterm tab open --cmd` can start any program, so an allowed `rusterm` goes around the list. They stay allowed in the first version.",
    "The rules guard against mistakes. They are not a security boundary.",
    "Tabs of agy and Codex have to be started again.",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub tokens: &'static [&'static str],
    pub decision: Decision,
    /// Extra Claude Code glob patterns matching flags after positional args.
    /// `agy` and Codex only compare command prefixes.
    pub claude_extra: &'static [&'static str],
    pub reason: &'static str,
}

/// Single canonical permission policy shared across Claude Code, `agy`, and Codex.
const POLICY: &[Rule] = &[
    // --- Allow while iterating ---
    Rule {
        tokens: &["rusterm"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Rusterm CLI (ask rules override update/upgrade)",
    },
    Rule {
        tokens: &["cargo"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "All Cargo subcommands except publish (ask rules override publish)",
    },
    Rule {
        tokens: &["git"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Git commands including normal push (ask rules override tags, force push, mirror, prune, delete)",
    },
    Rule {
        tokens: &["gh", "pr"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "GitHub pull request commands (ask rule overrides merge)",
    },
    Rule {
        tokens: &["gh", "issue"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "GitHub issue commands (ask rules override close/delete)",
    },
    Rule {
        tokens: &["gh", "run", "view"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "View a GitHub Actions run",
    },
    Rule {
        tokens: &["gh", "run", "list"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "List GitHub Actions runs",
    },
    Rule {
        tokens: &["gh", "run", "watch"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Watch a GitHub Actions run",
    },
    Rule {
        tokens: &["gh", "search"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "GitHub search",
    },
    Rule {
        tokens: &["gh", "release", "list"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "List GitHub releases",
    },
    Rule {
        tokens: &["gh", "release", "view"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "View a GitHub release",
    },
    Rule {
        tokens: &["./scripts/ci-docs.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository docs check script",
    },
    Rule {
        tokens: &["./scripts/ci-files.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository file classification check script",
    },
    Rule {
        tokens: &["./scripts/ci-gate.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository CI gate script",
    },
    Rule {
        tokens: &["./scripts/ci-names.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository naming check script",
    },
    Rule {
        tokens: &["./scripts/check-app.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository app check script",
    },
    Rule {
        tokens: &["./scripts/check-dmg.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository DMG check script",
    },
    Rule {
        tokens: &["./scripts/release-check.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository release check script",
    },
    Rule {
        tokens: &["./scripts/test-part.sh"],
        decision: Decision::Allow,
        claude_extra: &[],
        reason: "Repository test runner script",
    },
    // --- Ask first (beats allow in all three agents) ---
    Rule {
        tokens: &["git", "tag"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Creating, deleting, or editing git tags",
    },
    Rule {
        tokens: &["git", "push", "--tags"],
        decision: Decision::Ask,
        claude_extra: &[
            "git push * --tags",
            "git push * --tags *",
            "git push * refs/tags/*",
            "git push * tag *",
        ],
        reason: "Pushing git tags",
    },
    Rule {
        tokens: &["git", "push", "--follow-tags"],
        decision: Decision::Ask,
        claude_extra: &["git push * --follow-tags", "git push * --follow-tags *"],
        reason: "Pushing commits with tags",
    },
    Rule {
        tokens: &["gh", "release", "create"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Creating a GitHub release",
    },
    Rule {
        tokens: &["gh", "release", "edit"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Editing a GitHub release",
    },
    Rule {
        tokens: &["gh", "release", "delete"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Deleting a GitHub release",
    },
    Rule {
        tokens: &["gh", "release", "upload"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Uploading release assets",
    },
    Rule {
        tokens: &["gh", "release", "delete-asset"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Deleting release assets",
    },
    Rule {
        tokens: &["./scripts/draft-release.sh"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Creating a draft release",
    },
    Rule {
        tokens: &["./scripts/package-dmg.sh"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Packaging a release DMG",
    },
    Rule {
        tokens: &["gh", "workflow", "run"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Triggering a GitHub Actions workflow",
    },
    Rule {
        tokens: &["cargo", "publish"],
        decision: Decision::Ask,
        claude_extra: &["cargo +* publish", "cargo +* publish *"],
        reason: "Publishing a crate",
    },
    Rule {
        tokens: &["cargo", "+stable", "publish"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Publishing a crate with the stable toolchain",
    },
    Rule {
        tokens: &["cargo", "+beta", "publish"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Publishing a crate with the beta toolchain",
    },
    Rule {
        tokens: &["cargo", "+nightly", "publish"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Publishing a crate with the nightly toolchain",
    },
    Rule {
        tokens: &["rusterm", "update"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Installing a Rusterm update",
    },
    Rule {
        tokens: &["rusterm", "upgrade"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Installing a Rusterm upgrade",
    },
    Rule {
        tokens: &["./scripts/bundle-app.sh"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Building and installing the app bundle",
    },
    Rule {
        tokens: &["scripts/bundle-app.sh"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Building and installing the app bundle",
    },
    Rule {
        tokens: &["./scripts/create-signing-identity.sh"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Creating a code-signing identity",
    },
    Rule {
        tokens: &["gh", "pr", "merge"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Merging a pull request",
    },
    Rule {
        tokens: &["gh", "issue", "close"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Closing an issue",
    },
    Rule {
        tokens: &["gh", "issue", "delete"],
        decision: Decision::Ask,
        claude_extra: &[],
        reason: "Deleting an issue",
    },
    Rule {
        tokens: &["git", "push", "--force"],
        decision: Decision::Ask,
        claude_extra: &["git push * --force", "git push * --force *"],
        reason: "Force-pushing a branch",
    },
    Rule {
        tokens: &["git", "push", "--mirror"],
        decision: Decision::Ask,
        claude_extra: &["git push * --mirror", "git push * --mirror *"],
        reason: "Mirror-pushing all refs including tags and deletions",
    },
    Rule {
        tokens: &["git", "push", "--prune"],
        decision: Decision::Ask,
        claude_extra: &["git push * --prune", "git push * --prune *"],
        reason: "Pruning remote branches on push",
    },
    Rule {
        tokens: &["git", "push", "--force-with-lease"],
        decision: Decision::Ask,
        claude_extra: &[
            "git push * --force-with-lease",
            "git push * --force-with-lease *",
            "git push --force-with-lease=*",
            "git push * --force-with-lease=*",
            "git push * --force-with-lease=* *",
        ],
        reason: "Force-pushing a branch with lease",
    },
    Rule {
        tokens: &["git", "push", "--force-if-includes"],
        decision: Decision::Ask,
        claude_extra: &[
            "git push * --force-if-includes",
            "git push * --force-if-includes *",
        ],
        reason: "Force-pushing a branch with force-if-includes",
    },
    Rule {
        tokens: &["git", "push", "-f"],
        decision: Decision::Ask,
        claude_extra: &["git push * -f", "git push * -f *"],
        reason: "Force-pushing a branch",
    },
    Rule {
        tokens: &["git", "push", "--delete"],
        decision: Decision::Ask,
        claude_extra: &["git push * --delete", "git push * --delete *"],
        reason: "Deleting a remote branch",
    },
    Rule {
        tokens: &["git", "push", "-d"],
        decision: Decision::Ask,
        claude_extra: &["git push * -d", "git push * -d *"],
        reason: "Deleting a remote branch",
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Agy,
    Codex,
}

impl Agent {
    pub const ALL: [Agent; 3] = [Agent::Claude, Agent::Agy, Agent::Codex];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "claude" => Some(Self::Claude),
            "agy" => Some(Self::Agy),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Codex => "codex",
        }
    }

    pub fn config_path(self, env: &Env) -> PathBuf {
        match self {
            Self::Claude => env.home.join(".claude/settings.json"),
            Self::Agy => env.home.join(".gemini/antigravity-cli/settings.json"),
            Self::Codex => env.codex_home.join("rules/rusterm.rules"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Apply,
    Check,
    Undo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub agent: Option<Agent>,
    pub mode: Mode,
    pub dry_run: bool,
    pub json: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Caller {
    pub terminal: bool,
    pub claude_env: bool,
    pub agy_env: bool,
    pub codex_env: bool,
    pub parents: Vec<String>,
    pub tab_program: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Env {
    pub home: PathBuf,
    pub codex_home: PathBuf,
    pub path: OsString,
    pub caller: Caller,
    pub channel: String,
    pub now_secs: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Manifest {
    #[serde(default)]
    entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestEntry {
    path: String,
    existed: bool,
    #[serde(default)]
    backup_path: Option<String>,
    #[serde(default)]
    backup_sha256: Option<String>,
    written_sha256: String,
    #[serde(default)]
    added_allow: Vec<String>,
    #[serde(default)]
    added_ask: Vec<String>,
    #[serde(default)]
    added_lines: Vec<String>,
    #[serde(default)]
    added_header: bool,
    #[serde(default)]
    created_permissions_obj: bool,
    #[serde(default)]
    created_allow_arr: bool,
    #[serde(default)]
    created_ask_arr: bool,
}

fn merge_vec_unique(dst: &mut Vec<String>, extra: &[String]) {
    for item in extra {
        if !dst.iter().any(|existing| existing == item) {
            dst.push(item.clone());
        }
    }
}

fn merge_manifest_entry(existing: Option<&ManifestEntry>, fresh: ManifestEntry) -> ManifestEntry {
    let Some(prev) = existing else {
        return fresh;
    };
    if prev.path != fresh.path {
        return fresh;
    }
    let mut merged = prev.clone();
    // Intermediate edits may have happened since the first run, so undo must
    // remove only our recorded entries rather than overwriting with the old backup.
    merged.backup_path = None;
    merged.backup_sha256 = None;
    merged.written_sha256 = fresh.written_sha256;
    merged.added_header |= fresh.added_header;
    merge_vec_unique(&mut merged.added_allow, &fresh.added_allow);
    merge_vec_unique(&mut merged.added_ask, &fresh.added_ask);
    merge_vec_unique(&mut merged.added_lines, &fresh.added_lines);
    merged
}

pub fn usage() -> &'static str {
    concat!(
        "Usage:\n",
        "  ",
        crate::names::cli!(),
        " setup permission [--agent claude|agy|codex] [--dry-run] [--json]\n",
        "  ",
        crate::names::cli!(),
        " setup permission --check [--agent claude|agy|codex] [--json]\n",
        "  ",
        crate::names::cli!(),
        " setup permission --undo [--agent claude|agy|codex] [--dry-run] [--json]\n\n",
        "Writes the shared permission policy for Claude Code, agy, and Codex.\n",
        "Only a person at a terminal may run write modes; there is no --yes flag\n",
        "and no MCP tool. Read-only --check and --dry-run write nothing.\n",
    )
}

pub fn policy_rules() -> &'static [Rule] {
    POLICY
}

fn push_unique(out: &mut Vec<String>, item: String) {
    if !out.iter().any(|existing| existing == &item) {
        out.push(item);
    }
}

fn claude_rules_for(decision: Decision) -> Vec<String> {
    let mut out = Vec::new();
    for rule in POLICY.iter().filter(|r| r.decision == decision) {
        let joined = rule.tokens.join(" ");
        let is_script = rule.tokens.len() == 1 && rule.tokens[0].ends_with(".sh");
        if decision == Decision::Ask || is_script {
            push_unique(&mut out, format!("Bash({joined})"));
        }
        push_unique(&mut out, format!("Bash({joined} *)"));
        for extra in rule.claude_extra {
            push_unique(&mut out, format!("Bash({extra})"));
        }
    }
    out
}

pub fn claude_allow_rules() -> Vec<String> {
    claude_rules_for(Decision::Allow)
}

pub fn claude_ask_rules() -> Vec<String> {
    claude_rules_for(Decision::Ask)
}

fn agy_rules_for(decision: Decision) -> Vec<String> {
    let mut out = Vec::new();
    for rule in POLICY.iter().filter(|r| r.decision == decision) {
        push_unique(&mut out, format!("command({})", rule.tokens.join(" ")));
    }
    out
}

pub fn agy_allow_rules() -> Vec<String> {
    agy_rules_for(Decision::Allow)
}

pub fn agy_ask_rules() -> Vec<String> {
    agy_rules_for(Decision::Ask)
}

fn codex_rule_line(rule: &Rule) -> String {
    let pattern = rule
        .tokens
        .iter()
        .map(|tok| serde_json::to_string(tok).unwrap_or_else(|_| "\"\"".to_owned()))
        .collect::<Vec<_>>()
        .join(", ");
    match rule.decision {
        Decision::Allow => format!("prefix_rule(pattern = [{pattern}], decision = \"allow\")"),
        Decision::Ask => {
            let reason = serde_json::to_string(rule.reason).unwrap_or_else(|_| "\"\"".to_owned());
            format!(
                "prefix_rule(pattern = [{pattern}], decision = \"prompt\", justification = {reason})"
            )
        }
    }
}

fn codex_policy_lines() -> Vec<String> {
    POLICY.iter().map(codex_rule_line).collect()
}

pub fn codex_rules_text() -> String {
    let mut text = String::new();
    text.push_str(CODEX_HEADER);
    text.push('\n');
    for line in codex_policy_lines() {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

pub fn caller_from_env(
    vars: &[(String, String)],
    terminal: bool,
    parents: Vec<String>,
    tab_program: Option<String>,
) -> Caller {
    let has_any = |names: &[&str]| {
        vars.iter()
            .any(|(k, v)| !v.is_empty() && names.contains(&k.as_str()))
    };
    Caller {
        terminal,
        claude_env: has_any(CLAUDE_ENV_VARS),
        agy_env: has_any(AGY_ENV_VARS),
        codex_env: has_any(CODEX_ENV_VARS),
        parents,
        tab_program,
    }
}

fn is_agent_name(name: &str) -> bool {
    AGENT_BINARIES.contains(&name)
}

pub fn refusal_reason(caller: &Caller) -> Option<&'static str> {
    if caller.claude_env {
        return Some(
            "this command appears to be called from Claude Code; run it yourself in a terminal.",
        );
    }
    if caller.agy_env {
        return Some("this command appears to be called from agy; run it yourself in a terminal.");
    }
    if caller.codex_env {
        return Some(
            "this command appears to be called from Codex; run it yourself in a terminal.",
        );
    }
    if caller.parents.iter().any(|name| is_agent_name(name)) {
        return Some(
            "an agent process is an ancestor of this command; run it yourself in a terminal.",
        );
    }
    if caller.tab_program.as_deref().is_some_and(is_agent_name) {
        return Some(
            "this command was run inside an agent tab; run it yourself in a shell terminal.",
        );
    }
    if !caller.terminal {
        return Some("a terminal is required to confirm permission changes.");
    }
    None
}

pub fn parse(args: &[String]) -> Result<Options, String> {
    match args.first().map(String::as_str) {
        Some("permission") => {}
        _ => return Err(usage().trim_end().to_owned()),
    }
    let mut agent: Option<Agent> = None;
    let mut check = false;
    let mut undo = false;
    let mut dry_run = false;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--yes" | "-y" => {
                return Err(
                    "--yes is not supported: a person at a terminal must confirm permission changes."
                        .to_owned(),
                );
            }
            "--check" => {
                check = true;
                i += 1;
            }
            "--undo" => {
                undo = true;
                i += 1;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--agent" => {
                if agent.is_some() {
                    return Err("duplicate --agent flag.".to_owned());
                }
                let Some(raw) = args.get(i + 1) else {
                    return Err(
                        "flag '--agent' requires a value (claude, agy, or codex).".to_owned()
                    );
                };
                agent = Some(Agent::parse(raw).ok_or_else(|| {
                    format!("unknown agent '{raw}'. Supported: claude, agy, codex.")
                })?);
                i += 2;
            }
            _ if arg.starts_with("--agent=") => {
                if agent.is_some() {
                    return Err("duplicate --agent flag.".to_owned());
                }
                let raw = &arg["--agent=".len()..];
                agent = Some(Agent::parse(raw).ok_or_else(|| {
                    format!("unknown agent '{raw}'. Supported: claude, agy, codex.")
                })?);
                i += 1;
            }
            other => {
                return Err(format!(
                    "unknown argument '{other}'.\n{}",
                    usage().trim_end()
                ));
            }
        }
    }
    if check && undo {
        return Err("--check and --undo cannot be combined.".to_owned());
    }
    let mode = if check {
        Mode::Check
    } else if undo {
        Mode::Undo
    } else {
        Mode::Apply
    };
    Ok(Options {
        agent,
        mode,
        dry_run,
        json,
    })
}

fn manifest_path(env: &Env) -> PathBuf {
    env.home
        .join(format!(".{}", env.channel))
        .join("setup-permission.json")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn agent_installed(agent: Agent, path_env: &OsStr) -> bool {
    let name = agent.as_str();
    std::env::split_paths(path_env).any(|dir| is_executable_file(&dir.join(name)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSnapshot {
    existed: bool,
    dev: u64,
    ino: u64,
    sha256: Option<String>,
}

enum ExistingFile {
    Missing,
    Present {
        bytes: Vec<u8>,
        mode: u32,
        snapshot: FileSnapshot,
    },
}

fn missing_snapshot() -> FileSnapshot {
    FileSnapshot {
        existed: false,
        dev: 0,
        ino: 0,
        sha256: None,
    }
}

/// Checks every path component strictly beneath `base` so symlinks in parent
/// directories inside `HOME`/`CODEX_HOME` are refused while OS-level symlinks
/// like `/tmp -> /private/tmp` remain valid.
fn check_no_symlinks_under(base: &Path, path: &Path) -> Result<(), String> {
    let Ok(rel) = path.strip_prefix(base) else {
        return Ok(());
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("refusing to touch symlink {}", cur.display()));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => return Err(format!("cannot inspect {}: {err}", cur.display())),
        }
    }
    Ok(())
}

fn check_agent_path_symlinks(agent: Agent, env: &Env, path: &Path) -> Result<(), String> {
    let base = match agent {
        Agent::Claude | Agent::Agy => &env.home,
        Agent::Codex => {
            if env.codex_home == env.home.join(".codex") {
                &env.home
            } else {
                &env.codex_home
            }
        }
    };
    check_no_symlinks_under(base, path)
}

fn read_checked(path: &Path) -> Result<ExistingFile, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ExistingFile::Missing),
        Err(err) => return Err(format!("cannot inspect {}: {err}", path.display())),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(format!("refusing to touch symlink {}", path.display()));
    }
    if !ft.is_file() {
        return Err(format!(
            "refusing to touch non-regular file {}",
            path.display()
        ));
    }
    if meta.nlink() > 1 {
        return Err(format!(
            "refusing to touch hard-linked file {}",
            path.display()
        ));
    }
    let mode = meta.permissions().mode();
    if meta.permissions().readonly() || (mode & 0o200 == 0) {
        return Err(format!(
            "refusing to touch read-only file {}",
            path.display()
        ));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "refusing to touch oversized file {} (> {} bytes)",
            path.display(),
            MAX_FILE_BYTES
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "refusing to touch oversized file {} (> {} bytes)",
            path.display(),
            MAX_FILE_BYTES
        ));
    }
    let snapshot = FileSnapshot {
        existed: true,
        dev: meta.dev(),
        ino: meta.ino(),
        sha256: Some(sha256_hex(&bytes)),
    };
    Ok(ExistingFile::Present {
        bytes,
        mode,
        snapshot,
    })
}

fn verify_snapshot(path: &Path, expected: &FileSnapshot) -> Result<(), String> {
    let actual = match read_checked(path)? {
        ExistingFile::Missing => missing_snapshot(),
        ExistingFile::Present { snapshot, .. } => snapshot,
    };
    if &actual != expected {
        return Err(format!(
            "file {} changed while waiting for confirmation; skipped",
            path.display()
        ));
    }
    Ok(())
}

fn read_checked_readonly(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot inspect {}: {err}", path.display())),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(format!("refusing to follow symlink {}", path.display()));
    }
    if !ft.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "file exceeds {} bytes: {}",
            MAX_FILE_BYTES,
            path.display()
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "file exceeds {} bytes: {}",
            MAX_FILE_BYTES,
            path.display()
        ));
    }
    Ok(Some(bytes))
}

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err(format!("invalid path {}", path.display()));
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(parent) {
        if !meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            return Err(format!(
                "parent path is not a directory: {}",
                parent.display()
            ));
        }
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write through symlink parent directory: {}",
                parent.display()
            ));
        }
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(parent)
        .map_err(|err| format!("cannot create directory {}: {err}", parent.display()))
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    ensure_parent_dir(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid path {}", path.display()))?;
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("config");
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (tmp_path, mut tmp_file) = loop {
        let candidate = parent.join(format!(".{file_name}.rusterm-tmp-{pid}-{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode & 0o777)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(err) => {
                return Err(format!(
                    "cannot create temporary file {}: {err}",
                    candidate.display()
                ));
            }
        }
    };
    let result = (|| {
        tmp_file
            .write_all(bytes)
            .map_err(|err| format!("cannot write {}: {err}", tmp_path.display()))?;
        tmp_file
            .sync_all()
            .map_err(|err| format!("cannot sync {}: {err}", tmp_path.display()))?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode & 0o777))
            .map_err(|err| format!("cannot set permissions on {}: {err}", tmp_path.display()))?;
        drop(tmp_file);
        fs::rename(&tmp_path, path)
            .map_err(|err| format!("cannot replace {}: {err}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn write_backup(path: &Path, bytes: &[u8], now_secs: u64) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid path {}", path.display()))?;
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("config");
    let mut seq = 0u32;
    loop {
        let name = if seq == 0 {
            format!("{file_name}.rusterm-bak.{now_secs}")
        } else {
            format!("{file_name}.rusterm-bak.{now_secs}.{seq}")
        };
        let backup = parent.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(bytes)
                    .map_err(|err| format!("cannot write backup {}: {err}", backup.display()))?;
                file.sync_all()
                    .map_err(|err| format!("cannot sync backup {}: {err}", backup.display()))?;
                return Ok(backup);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && seq < 1000 => {
                seq += 1;
            }
            Err(err) => {
                return Err(format!("cannot create backup {}: {err}", backup.display()));
            }
        }
    }
}

fn prepare_manifest_dir(env: &Env) -> Result<(), String> {
    let path = manifest_path(env);
    check_no_symlinks_under(&env.home, &path)?;
    // Verify existing manifest (if any) is writable and not a symlink/hardlink.
    let _ = read_checked(&path)?;
    ensure_parent_dir(&path)?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid manifest path {}", path.display()))?;
    let probe = parent.join(format!(".setup-permission.probe-{}", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
        .map_err(|err| {
            format!(
                "manifest directory {} is not writable: {err}",
                parent.display()
            )
        })?;
    drop(file);
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn load_manifest(env: &Env) -> Result<Manifest, String> {
    let path = manifest_path(env);
    check_no_symlinks_under(&env.home, &path)?;
    let Some(bytes) = read_checked_readonly(&path)? else {
        return Ok(Manifest::default());
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("manifest {} is not valid UTF-8", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|err| format!("manifest {} is not valid JSON: {err}", path.display()))
}

fn save_manifest(env: &Env, manifest: &Manifest) -> Result<(), String> {
    let path = manifest_path(env);
    check_no_symlinks_under(&env.home, &path)?;
    if manifest.entries.is_empty() {
        if path.exists() {
            fs::remove_file(&path)
                .map_err(|err| format!("cannot remove manifest {}: {err}", path.display()))?;
        }
        return Ok(());
    }
    let mut bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|err| format!("cannot serialize manifest: {err}"))?;
    bytes.push(b'\n');
    write_atomic(&path, &bytes, 0o600)
}

fn parse_json_object(bytes: &[u8], path: &Path) -> Result<Map<String, Value>, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| format!("{} is not valid UTF-8", path.display()))?;
    let value: Value = serde_json::from_str(text)
        .map_err(|err| format!("{} is not valid JSON: {err}", path.display()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(format!(
            "{} must contain a JSON object at the top level",
            path.display()
        )),
    }
}

fn validate_string_array<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    path: &Path,
) -> Result<Option<Vec<&'a str>>, String> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let arr = val.as_array().ok_or_else(|| {
        format!(
            "{}: permissions.{key} must be an array of strings",
            path.display()
        )
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let s = entry.as_str().ok_or_else(|| {
            format!(
                "{}: permissions.{key} contains a non-string entry",
                path.display()
            )
        })?;
        out.push(s);
    }
    Ok(Some(out))
}

fn check_output_size(bytes: &[u8], path: &Path) -> Result<(), String> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "refusing to write {}: resulting file would exceed {} bytes",
            path.display(),
            MAX_FILE_BYTES
        ));
    }
    Ok(())
}

/// Validates basic Starlark/Codex `.rules` structure: closed string literals,
/// balanced `()`/`[]`/`{}`, and complete top-level calls (rejects truncated
/// `prefix_rule(` or unclosed quotes/brackets without spawning `codex`).
fn validate_codex_rules(text: &str, path: &Path) -> Result<(), String> {
    let mut stack: Vec<char> = Vec::new();
    let mut in_comment = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut seen_paren_at_top = false;
    let mut has_statement_text = false;

    for ch in text.chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if let Some(q) = quote {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            } else if ch == '\n' {
                return Err(format!(
                    "{}: unclosed string literal in Codex rules file",
                    path.display()
                ));
            }
            continue;
        }
        match ch {
            '#' => in_comment = true,
            '"' | '\'' => {
                if stack.is_empty() && !ch.is_whitespace() {
                    has_statement_text = true;
                }
                quote = Some(ch);
            }
            '(' | '[' | '{' => {
                if stack.is_empty() && ch == '(' {
                    seen_paren_at_top = true;
                }
                stack.push(ch);
            }
            ')' | ']' | '}' => {
                let expected = match ch {
                    ')' => '(',
                    ']' => '[',
                    '}' => '{',
                    _ => unreachable!(),
                };
                if stack.pop() != Some(expected) {
                    return Err(format!(
                        "{}: unmatched '{ch}' in Codex rules file",
                        path.display()
                    ));
                }
            }
            '\n' if stack.is_empty() => {
                if has_statement_text && !seen_paren_at_top {
                    return Err(format!(
                        "{}: invalid statement in Codex rules file",
                        path.display()
                    ));
                }
                has_statement_text = false;
                seen_paren_at_top = false;
            }
            c if !c.is_whitespace() && stack.is_empty() => {
                has_statement_text = true;
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err(format!(
            "{}: unclosed string literal in Codex rules file",
            path.display()
        ));
    }
    if !stack.is_empty() {
        return Err(format!(
            "{}: unclosed delimiter in Codex rules file",
            path.display()
        ));
    }
    if has_statement_text && !seen_paren_at_top {
        return Err(format!(
            "{}: invalid statement in Codex rules file",
            path.display()
        ));
    }
    Ok(())
}

struct JsonPlan {
    agent: Agent,
    path: PathBuf,
    existed: bool,
    original_bytes: Option<Vec<u8>>,
    snapshot: FileSnapshot,
    mode: u32,
    new_bytes: Vec<u8>,
    added_allow: Vec<String>,
    added_ask: Vec<String>,
    created_permissions_obj: bool,
    created_allow_arr: bool,
    created_ask_arr: bool,
}

fn plan_json_apply(
    agent: Agent,
    env: &Env,
    path: PathBuf,
    allow_want: &[String],
    ask_want: &[String],
    writable: bool,
) -> Result<JsonPlan, String> {
    check_agent_path_symlinks(agent, env, &path)?;
    let (existed, original_bytes, mode, snapshot) = if writable {
        match read_checked(&path)? {
            ExistingFile::Missing => (false, None, 0o600, missing_snapshot()),
            ExistingFile::Present {
                bytes,
                mode,
                snapshot,
            } => (true, Some(bytes), mode, snapshot),
        }
    } else {
        match read_checked_readonly(&path)? {
            None => (false, None, 0o600, missing_snapshot()),
            Some(bytes) => {
                let snap = FileSnapshot {
                    existed: true,
                    dev: 0,
                    ino: 0,
                    sha256: Some(sha256_hex(&bytes)),
                };
                (true, Some(bytes), 0o600, snap)
            }
        }
    };

    let mut root = match &original_bytes {
        None => Map::new(),
        Some(bytes) => parse_json_object(bytes, &path)?,
    };

    let created_permissions_obj = !root.contains_key("permissions");
    if created_permissions_obj {
        root.insert("permissions".to_owned(), Value::Object(Map::new()));
    }
    let perms = root
        .get_mut("permissions")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("{}: permissions must be a JSON object", path.display()))?;

    let existing_allow: BTreeSet<String> = validate_string_array(perms, "allow", &path)?
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let existing_ask: BTreeSet<String> = validate_string_array(perms, "ask", &path)?
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect();
    // Validate deny without ever modifying it.
    let _ = validate_string_array(perms, "deny", &path)?;

    let added_allow: Vec<String> = allow_want
        .iter()
        .filter(|rule| !existing_allow.contains(*rule))
        .cloned()
        .collect();
    let added_ask: Vec<String> = ask_want
        .iter()
        .filter(|rule| !existing_ask.contains(*rule))
        .cloned()
        .collect();

    let created_allow_arr = !perms.contains_key("allow");
    let created_ask_arr = !perms.contains_key("ask");

    if !added_allow.is_empty() {
        let arr = perms
            .entry("allow".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| format!("{}: permissions.allow must be an array", path.display()))?;
        for rule in &added_allow {
            arr.push(Value::String(rule.clone()));
        }
    }
    if !added_ask.is_empty() {
        let arr = perms
            .entry("ask".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| format!("{}: permissions.ask must be an array", path.display()))?;
        for rule in &added_ask {
            arr.push(Value::String(rule.clone()));
        }
    }

    let mut new_bytes = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|err| format!("cannot format JSON for {}: {err}", path.display()))?;
    new_bytes.push(b'\n');
    if !added_allow.is_empty() || !added_ask.is_empty() {
        check_output_size(&new_bytes, &path)?;
    }

    Ok(JsonPlan {
        agent,
        path,
        existed,
        original_bytes,
        snapshot,
        mode,
        new_bytes,
        added_allow,
        added_ask,
        created_permissions_obj,
        created_allow_arr,
        created_ask_arr,
    })
}

struct CodexPlan {
    path: PathBuf,
    existed: bool,
    original_bytes: Option<Vec<u8>>,
    snapshot: FileSnapshot,
    mode: u32,
    new_bytes: Vec<u8>,
    added_lines: Vec<String>,
    added_header: bool,
}

fn plan_codex_apply(env: &Env, path: PathBuf, writable: bool) -> Result<CodexPlan, String> {
    check_agent_path_symlinks(Agent::Codex, env, &path)?;
    let (existed, original_bytes, mode, snapshot) = if writable {
        match read_checked(&path)? {
            ExistingFile::Missing => (false, None, 0o600, missing_snapshot()),
            ExistingFile::Present {
                bytes,
                mode,
                snapshot,
            } => (true, Some(bytes), mode, snapshot),
        }
    } else {
        match read_checked_readonly(&path)? {
            None => (false, None, 0o600, missing_snapshot()),
            Some(bytes) => {
                let snap = FileSnapshot {
                    existed: true,
                    dev: 0,
                    ino: 0,
                    sha256: Some(sha256_hex(&bytes)),
                };
                (true, Some(bytes), 0o600, snap)
            }
        }
    };

    let existing_text = match &original_bytes {
        None => String::new(),
        Some(bytes) => std::str::from_utf8(bytes)
            .map_err(|_| format!("{} is not valid UTF-8", path.display()))?
            .to_owned(),
    };
    if !existing_text.is_empty() {
        validate_codex_rules(&existing_text, &path)?;
    }

    let existing_lines: BTreeSet<&str> = existing_text.lines().map(str::trim).collect();
    let want_lines = codex_policy_lines();
    let added_lines: Vec<String> = want_lines
        .into_iter()
        .filter(|line| !existing_lines.contains(line.as_str()))
        .collect();

    let eol = if existing_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut new_text = existing_text;
    let mut added_header = false;
    if !added_lines.is_empty() {
        if !new_text.is_empty() && !new_text.ends_with('\n') {
            new_text.push_str(eol);
        }
        if !new_text.lines().any(|l| l.trim() == CODEX_HEADER) {
            new_text.push_str(CODEX_HEADER);
            new_text.push_str(eol);
            added_header = true;
        }
        for line in &added_lines {
            new_text.push_str(line);
            new_text.push_str(eol);
        }
    }
    let new_bytes = new_text.into_bytes();
    if !added_lines.is_empty() {
        check_output_size(&new_bytes, &path)?;
    }

    Ok(CodexPlan {
        path,
        existed,
        original_bytes,
        snapshot,
        mode,
        new_bytes,
        added_lines,
        added_header,
    })
}

enum ApplyItem {
    Skipped {
        agent: Agent,
        reason: &'static str,
    },
    Failed {
        agent: Agent,
        path: PathBuf,
        error: String,
    },
    UpToDate {
        agent: Agent,
        path: PathBuf,
    },
    Json(JsonPlan),
    Codex(CodexPlan),
}

enum UndoAction {
    RemoveFile,
    RestoreBackup {
        bytes: Vec<u8>,
    },
    Rewrite {
        bytes: Vec<u8>,
        removed_count: usize,
    },
    Noop,
}

enum UndoItem {
    Skipped {
        agent: Agent,
        reason: &'static str,
    },
    Failed {
        agent: Agent,
        path: PathBuf,
        error: String,
    },
    Planned {
        agent: Agent,
        path: PathBuf,
        mode: u32,
        snapshot: FileSnapshot,
        action: UndoAction,
    },
}

fn plan_json_undo(entry: &ManifestEntry, current: &[u8]) -> Result<UndoAction, String> {
    let path = Path::new(&entry.path);
    let mut root = parse_json_object(current, path)?;
    let remove_allow: BTreeSet<&str> = entry.added_allow.iter().map(String::as_str).collect();
    let remove_ask: BTreeSet<&str> = entry.added_ask.iter().map(String::as_str).collect();
    let mut removed_count = 0usize;

    if let Some(perms_val) = root.get_mut("permissions") {
        let perms = perms_val
            .as_object_mut()
            .ok_or_else(|| format!("{}: permissions must be a JSON object", path.display()))?;
        if let Some(allow) = perms.get_mut("allow") {
            let arr = allow
                .as_array_mut()
                .ok_or_else(|| format!("{}: permissions.allow must be an array", path.display()))?;
            let before = arr.len();
            arr.retain(|v| v.as_str().is_none_or(|s| !remove_allow.contains(s)));
            removed_count += before - arr.len();
            if entry.created_allow_arr && arr.is_empty() {
                perms.remove("allow");
            }
        }
        if let Some(ask) = perms.get_mut("ask") {
            let arr = ask
                .as_array_mut()
                .ok_or_else(|| format!("{}: permissions.ask must be an array", path.display()))?;
            let before = arr.len();
            arr.retain(|v| v.as_str().is_none_or(|s| !remove_ask.contains(s)));
            removed_count += before - arr.len();
            if entry.created_ask_arr && arr.is_empty() {
                perms.remove("ask");
            }
        }
        if entry.created_permissions_obj && perms.is_empty() {
            root.remove("permissions");
        }
    }

    if !entry.existed && root.is_empty() {
        return Ok(UndoAction::RemoveFile);
    }
    if removed_count == 0 {
        return Ok(UndoAction::Noop);
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|err| format!("cannot format JSON for {}: {err}", path.display()))?;
    bytes.push(b'\n');
    check_output_size(&bytes, path)?;
    Ok(UndoAction::Rewrite {
        bytes,
        removed_count,
    })
}

fn plan_codex_undo(entry: &ManifestEntry, current: &[u8]) -> Result<UndoAction, String> {
    let path = Path::new(&entry.path);
    let text = std::str::from_utf8(current)
        .map_err(|_| format!("{} is not valid UTF-8", path.display()))?;
    let remove: BTreeSet<&str> = entry.added_lines.iter().map(String::as_str).collect();
    let remove_header = entry.added_header || !entry.existed;
    let mut kept: Vec<&str> = Vec::new();
    let mut removed_count = 0usize;
    for chunk in text.split_inclusive('\n') {
        let trimmed = chunk.trim();
        if remove.contains(trimmed) {
            removed_count += 1;
        } else if remove_header && trimmed == CODEX_HEADER {
            // Drop the header we inserted, preserving surrounding line endings.
        } else {
            kept.push(chunk);
        }
    }
    let has_user_rules = kept
        .iter()
        .any(|line| !line.trim().is_empty() && line.trim() != CODEX_HEADER);
    if !entry.existed && !has_user_rules {
        return Ok(UndoAction::RemoveFile);
    }
    if removed_count == 0 {
        return Ok(UndoAction::Noop);
    }
    let out: String = kept.concat();
    let bytes = out.into_bytes();
    check_output_size(&bytes, path)?;
    Ok(UndoAction::Rewrite {
        bytes,
        removed_count,
    })
}

fn selected_agents(options: &Options) -> Vec<Agent> {
    match options.agent {
        Some(agent) => vec![agent],
        None => Agent::ALL.to_vec(),
    }
}

fn prompt_confirm<R: BufRead, W: Write>(question: &str, input: &mut R, out: &mut W) -> bool {
    let _ = write!(out, "{question}");
    let _ = out.flush();
    let mut line = String::new();
    input.read_line(&mut line).is_ok()
        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn print_limits<W: Write>(out: &mut W) {
    let _ = writeln!(out, "\nKnown limits:");
    for limit in KNOWN_LIMITS {
        let _ = writeln!(out, "  - {limit}");
    }
}

pub fn run<R: BufRead, W: Write, E: Write>(
    options: &Options,
    env: &Env,
    input: &mut R,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let read_only = options.mode == Mode::Check || options.dry_run;
    if !read_only {
        if let Some(reason) = refusal_reason(&env.caller) {
            let _ = writeln!(stderr, "{CLI} setup permission: refused: {reason}");
            return 1;
        }
    }

    match options.mode {
        Mode::Apply | Mode::Check => run_apply_or_check(options, env, input, stdout, stderr),
        Mode::Undo => run_undo(options, env, input, stdout, stderr),
    }
}

fn run_apply_or_check<R: BufRead, W: Write, E: Write>(
    options: &Options,
    env: &Env,
    input: &mut R,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let is_check = options.mode == Mode::Check;
    let writable = !is_check && !options.dry_run;
    let mut items = Vec::new();
    let mut has_error = false;
    let mut has_changes = false;

    for agent in selected_agents(options) {
        if !agent_installed(agent, &env.path) {
            items.push(ApplyItem::Skipped {
                agent,
                reason: "not installed",
            });
            continue;
        }
        let path = agent.config_path(env);
        let planned = match agent {
            Agent::Claude => plan_json_apply(
                agent,
                env,
                path.clone(),
                &claude_allow_rules(),
                &claude_ask_rules(),
                writable,
            )
            .map(|p| {
                if p.added_allow.is_empty() && p.added_ask.is_empty() {
                    ApplyItem::UpToDate {
                        agent,
                        path: p.path,
                    }
                } else {
                    ApplyItem::Json(p)
                }
            }),
            Agent::Agy => plan_json_apply(
                agent,
                env,
                path.clone(),
                &agy_allow_rules(),
                &agy_ask_rules(),
                writable,
            )
            .map(|p| {
                if p.added_allow.is_empty() && p.added_ask.is_empty() {
                    ApplyItem::UpToDate {
                        agent,
                        path: p.path,
                    }
                } else {
                    ApplyItem::Json(p)
                }
            }),
            Agent::Codex => plan_codex_apply(env, path.clone(), writable).map(|p| {
                if p.added_lines.is_empty() {
                    ApplyItem::UpToDate {
                        agent,
                        path: p.path,
                    }
                } else {
                    ApplyItem::Codex(p)
                }
            }),
        };
        match planned {
            Ok(item) => {
                if matches!(item, ApplyItem::Json(_) | ApplyItem::Codex(_)) {
                    has_changes = true;
                }
                items.push(item);
            }
            Err(error) => {
                has_error = true;
                items.push(ApplyItem::Failed { agent, path, error });
            }
        }
    }

    if !options.json {
        for item in &items {
            match item {
                ApplyItem::Skipped { agent, reason } => {
                    let _ = writeln!(stdout, "{}: skipped ({reason})", agent.as_str());
                }
                ApplyItem::Failed { agent, path, error } => {
                    let _ = writeln!(stderr, "{}: {} ({error})", agent.as_str(), path.display());
                }
                ApplyItem::UpToDate { agent, path } => {
                    let _ = writeln!(
                        stdout,
                        "{}: up to date ({})",
                        agent.as_str(),
                        path.display()
                    );
                }
                ApplyItem::Json(p) => {
                    let verb = if p.existed { "update" } else { "create" };
                    let _ = writeln!(
                        stdout,
                        "{}: will {verb} {} (+{} allow, +{} ask)",
                        p.agent.as_str(),
                        p.path.display(),
                        p.added_allow.len(),
                        p.added_ask.len()
                    );
                }
                ApplyItem::Codex(p) => {
                    let verb = if p.existed { "update" } else { "create" };
                    let _ = writeln!(
                        stdout,
                        "codex: will {verb} {} (+{} rule(s))",
                        p.path.display(),
                        p.added_lines.len()
                    );
                }
            }
        }
        print_limits(stdout);
    }

    if is_check {
        if options.json {
            let value = json_apply_report("check", &items, false, has_error);
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        }
        return if has_changes || has_error { 1 } else { 0 };
    }

    if options.dry_run {
        if options.json {
            let value = json_apply_report("dry_run", &items, false, has_error);
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        }
        return i32::from(has_error);
    }

    if !has_changes {
        if options.json {
            let value = json_apply_report("apply", &items, false, has_error);
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        } else if !has_error {
            let _ = writeln!(stdout, "Already up to date. Nothing was changed.");
        }
        return i32::from(has_error);
    }

    let confirmed = if options.json {
        let preview = json_apply_report("preview", &items, false, has_error);
        let _ = writeln!(
            stderr,
            "{}",
            serde_json::to_string_pretty(&preview).unwrap_or_default()
        );
        prompt_confirm("Apply these changes? [y/N] ", input, stderr)
    } else {
        prompt_confirm("Apply these changes? [y/N] ", input, stdout)
    };
    if !confirmed {
        if options.json {
            let value = json_apply_report("declined", &items, false, has_error);
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        } else {
            let _ = writeln!(stdout, "Nothing was changed.");
        }
        return 1;
    }

    if let Err(err) = prepare_manifest_dir(env) {
        let _ = writeln!(stderr, "{CLI} setup permission: {err}");
        return 1;
    }
    let mut manifest = match load_manifest(env) {
        Ok(m) => m,
        Err(err) => {
            let _ = writeln!(stderr, "{CLI} setup permission: {err}");
            return 1;
        }
    };

    let mut write_error = has_error;
    for item in &items {
        match item {
            ApplyItem::Json(p) => {
                if let Err(err) = check_agent_path_symlinks(p.agent, env, &p.path)
                    .and_then(|()| verify_snapshot(&p.path, &p.snapshot))
                {
                    let _ = writeln!(stderr, "{}: {err}", p.agent.as_str());
                    write_error = true;
                    continue;
                }
                let (backup_path, backup_sha256) = match &p.original_bytes {
                    Some(orig) => match write_backup(&p.path, orig, env.now_secs) {
                        Ok(bp) => (Some(bp), Some(sha256_hex(orig))),
                        Err(err) => {
                            let _ = writeln!(stderr, "{}: {err}", p.agent.as_str());
                            write_error = true;
                            continue;
                        }
                    },
                    None => (None, None),
                };
                if let Err(err) = write_atomic(&p.path, &p.new_bytes, p.mode) {
                    let _ = writeln!(stderr, "{}: {err}", p.agent.as_str());
                    write_error = true;
                    continue;
                }
                let fresh = ManifestEntry {
                    path: p.path.to_string_lossy().into_owned(),
                    existed: p.existed,
                    backup_path: backup_path.map(|b| b.to_string_lossy().into_owned()),
                    backup_sha256,
                    written_sha256: sha256_hex(&p.new_bytes),
                    added_allow: p.added_allow.clone(),
                    added_ask: p.added_ask.clone(),
                    added_lines: Vec::new(),
                    added_header: false,
                    created_permissions_obj: p.created_permissions_obj,
                    created_allow_arr: p.created_allow_arr,
                    created_ask_arr: p.created_ask_arr,
                };
                let key = p.agent.as_str().to_owned();
                let prev = manifest.entries.get(&key).cloned();
                let merged = merge_manifest_entry(prev.as_ref(), fresh);
                manifest.entries.insert(key.clone(), merged);
                if let Err(err) = save_manifest(env, &manifest) {
                    let _ = match (&p.original_bytes, p.existed) {
                        (Some(orig), true) => write_atomic(&p.path, orig, p.mode),
                        _ => fs::remove_file(&p.path)
                            .map_err(|e| format!("cannot remove {}: {e}", p.path.display())),
                    };
                    match prev {
                        Some(old) => {
                            manifest.entries.insert(key, old);
                        }
                        None => {
                            manifest.entries.remove(&key);
                        }
                    }
                    let _ = writeln!(stderr, "{CLI} setup permission: {err}");
                    write_error = true;
                    break;
                }
            }
            ApplyItem::Codex(p) => {
                if let Err(err) = check_agent_path_symlinks(Agent::Codex, env, &p.path)
                    .and_then(|()| verify_snapshot(&p.path, &p.snapshot))
                {
                    let _ = writeln!(stderr, "codex: {err}");
                    write_error = true;
                    continue;
                }
                let (backup_path, backup_sha256) = match &p.original_bytes {
                    Some(orig) => match write_backup(&p.path, orig, env.now_secs) {
                        Ok(bp) => (Some(bp), Some(sha256_hex(orig))),
                        Err(err) => {
                            let _ = writeln!(stderr, "codex: {err}");
                            write_error = true;
                            continue;
                        }
                    },
                    None => (None, None),
                };
                if let Err(err) = write_atomic(&p.path, &p.new_bytes, p.mode) {
                    let _ = writeln!(stderr, "codex: {err}");
                    write_error = true;
                    continue;
                }
                let fresh = ManifestEntry {
                    path: p.path.to_string_lossy().into_owned(),
                    existed: p.existed,
                    backup_path: backup_path.map(|b| b.to_string_lossy().into_owned()),
                    backup_sha256,
                    written_sha256: sha256_hex(&p.new_bytes),
                    added_allow: Vec::new(),
                    added_ask: Vec::new(),
                    added_lines: p.added_lines.clone(),
                    added_header: p.added_header,
                    created_permissions_obj: false,
                    created_allow_arr: false,
                    created_ask_arr: false,
                };
                let key = Agent::Codex.as_str().to_owned();
                let prev = manifest.entries.get(&key).cloned();
                let merged = merge_manifest_entry(prev.as_ref(), fresh);
                manifest.entries.insert(key.clone(), merged);
                if let Err(err) = save_manifest(env, &manifest) {
                    let _ = match (&p.original_bytes, p.existed) {
                        (Some(orig), true) => write_atomic(&p.path, orig, p.mode),
                        _ => fs::remove_file(&p.path)
                            .map_err(|e| format!("cannot remove {}: {e}", p.path.display())),
                    };
                    match prev {
                        Some(old) => {
                            manifest.entries.insert(key, old);
                        }
                        None => {
                            manifest.entries.remove(&key);
                        }
                    }
                    let _ = writeln!(stderr, "{CLI} setup permission: {err}");
                    write_error = true;
                    break;
                }
            }
            ApplyItem::Skipped { .. } | ApplyItem::Failed { .. } | ApplyItem::UpToDate { .. } => {}
        }
    }

    if options.json {
        let value = json_apply_report("apply", &items, !write_error, write_error);
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_default()
        );
    }

    i32::from(write_error)
}

fn json_apply_report(mode: &str, items: &[ApplyItem], applied: bool, has_error: bool) -> Value {
    let entries: Vec<Value> = items
        .iter()
        .map(|item| match item {
            ApplyItem::Skipped { agent, reason } => json!({
                "agent": agent.as_str(),
                "status": "skipped",
                "reason": reason,
            }),
            ApplyItem::Failed { agent, path, error } => json!({
                "agent": agent.as_str(),
                "path": path.to_string_lossy(),
                "status": "error",
                "error": error,
            }),
            ApplyItem::UpToDate { agent, path } => json!({
                "agent": agent.as_str(),
                "path": path.to_string_lossy(),
                "status": "up_to_date",
            }),
            ApplyItem::Json(p) => json!({
                "agent": p.agent.as_str(),
                "path": p.path.to_string_lossy(),
                "status": if p.existed { "update" } else { "create" },
                "added_allow": p.added_allow,
                "added_ask": p.added_ask,
            }),
            ApplyItem::Codex(p) => json!({
                "agent": "codex",
                "path": p.path.to_string_lossy(),
                "status": if p.existed { "update" } else { "create" },
                "added_rules": p.added_lines,
            }),
        })
        .collect();
    json!({
        "mode": mode,
        "applied": applied,
        "ok": !has_error,
        "agents": entries,
        "known_limits": KNOWN_LIMITS,
    })
}

fn run_undo<R: BufRead, W: Write, E: Write>(
    options: &Options,
    env: &Env,
    input: &mut R,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let mut manifest = match load_manifest(env) {
        Ok(m) => m,
        Err(err) => {
            let _ = writeln!(stderr, "{CLI} setup permission --undo: {err}");
            return 1;
        }
    };

    let writable = !options.dry_run;
    let mut items = Vec::new();
    let mut has_error = false;
    let mut has_changes = false;

    for agent in selected_agents(options) {
        let Some(entry) = manifest.entries.get(agent.as_str()) else {
            items.push(UndoItem::Skipped {
                agent,
                reason: "nothing recorded to undo",
            });
            continue;
        };
        let path = PathBuf::from(&entry.path);
        if let Err(error) = check_agent_path_symlinks(agent, env, &path) {
            has_error = true;
            items.push(UndoItem::Failed { agent, path, error });
            continue;
        }
        let file = if writable {
            read_checked(&path)
        } else {
            read_checked_readonly(&path).map(|opt| match opt {
                Some(bytes) => ExistingFile::Present {
                    snapshot: FileSnapshot {
                        existed: true,
                        dev: 0,
                        ino: 0,
                        sha256: Some(sha256_hex(&bytes)),
                    },
                    bytes,
                    mode: 0o600,
                },
                None => ExistingFile::Missing,
            })
        };
        let (bytes, mode, snapshot) = match file {
            Ok(ExistingFile::Missing) => {
                items.push(UndoItem::Planned {
                    agent,
                    path,
                    mode: 0o600,
                    snapshot: missing_snapshot(),
                    action: UndoAction::Noop,
                });
                continue;
            }
            Ok(ExistingFile::Present {
                bytes,
                mode,
                snapshot,
            }) => (bytes, mode, snapshot),
            Err(error) => {
                has_error = true;
                items.push(UndoItem::Failed { agent, path, error });
                continue;
            }
        };

        let unchanged = sha256_hex(&bytes) == entry.written_sha256;
        let action = if unchanged && !entry.existed {
            Ok(UndoAction::RemoveFile)
        } else if unchanged && entry.existed {
            let verified_backup = entry
                .backup_path
                .as_deref()
                .zip(entry.backup_sha256.as_deref())
                .and_then(|(backup, expected_sha)| {
                    let orig = read_checked_readonly(Path::new(backup)).ok().flatten()?;
                    (sha256_hex(&orig) == expected_sha).then_some(orig)
                });
            if let Some(orig) = verified_backup {
                Ok(UndoAction::RestoreBackup { bytes: orig })
            } else {
                if entry.backup_path.is_some() {
                    let _ = writeln!(
                        stderr,
                        "{}: backup missing or checksum mismatch; removing only recorded entries instead",
                        agent.as_str()
                    );
                }
                match agent {
                    Agent::Claude | Agent::Agy => plan_json_undo(entry, &bytes),
                    Agent::Codex => plan_codex_undo(entry, &bytes),
                }
            }
        } else {
            match agent {
                Agent::Claude | Agent::Agy => plan_json_undo(entry, &bytes),
                Agent::Codex => plan_codex_undo(entry, &bytes),
            }
        };

        match action {
            Ok(act) => {
                if !matches!(act, UndoAction::Noop) {
                    has_changes = true;
                }
                items.push(UndoItem::Planned {
                    agent,
                    path,
                    mode,
                    snapshot,
                    action: act,
                });
            }
            Err(error) => {
                has_error = true;
                items.push(UndoItem::Failed { agent, path, error });
            }
        }
    }

    if !options.json {
        for item in &items {
            match item {
                UndoItem::Skipped { agent, reason } => {
                    let _ = writeln!(stdout, "{}: skipped ({reason})", agent.as_str());
                }
                UndoItem::Failed { agent, path, error } => {
                    let _ = writeln!(stderr, "{}: {} ({error})", agent.as_str(), path.display());
                }
                UndoItem::Planned {
                    agent,
                    path,
                    action,
                    ..
                } => match action {
                    UndoAction::RemoveFile => {
                        let _ =
                            writeln!(stdout, "{}: will remove {}", agent.as_str(), path.display());
                    }
                    UndoAction::RestoreBackup { .. } => {
                        let _ = writeln!(
                            stdout,
                            "{}: will restore backup to {}",
                            agent.as_str(),
                            path.display()
                        );
                    }
                    UndoAction::Rewrite { removed_count, .. } => {
                        let _ = writeln!(
                            stdout,
                            "{}: will remove {removed_count} added entry/entries from {}",
                            agent.as_str(),
                            path.display()
                        );
                    }
                    UndoAction::Noop => {
                        let _ = writeln!(
                            stdout,
                            "{}: nothing to undo ({})",
                            agent.as_str(),
                            path.display()
                        );
                    }
                },
            }
        }
        print_limits(stdout);
    }

    if options.dry_run {
        if options.json {
            let value = json_undo_report("dry_run_undo", &items, false, has_error);
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        }
        return i32::from(has_error);
    }

    if !has_changes {
        if options.json {
            let value = json_undo_report("undo", &items, false, has_error);
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        } else if !has_error {
            let _ = writeln!(stdout, "Nothing to undo.");
        }
        return i32::from(has_error);
    }

    let confirmed = if options.json {
        let preview = json_undo_report("preview_undo", &items, false, has_error);
        let _ = writeln!(
            stderr,
            "{}",
            serde_json::to_string_pretty(&preview).unwrap_or_default()
        );
        prompt_confirm("Undo these changes? [y/N] ", input, stderr)
    } else {
        prompt_confirm("Undo these changes? [y/N] ", input, stdout)
    };
    if !confirmed {
        if options.json {
            let value = json_undo_report("declined", &items, false, has_error);
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        } else {
            let _ = writeln!(stdout, "Nothing was changed.");
        }
        return 1;
    }

    if let Err(err) = prepare_manifest_dir(env) {
        let _ = writeln!(stderr, "{CLI} setup permission --undo: {err}");
        return 1;
    }

    let mut write_error = has_error;
    for item in &items {
        let UndoItem::Planned {
            agent,
            path,
            mode,
            snapshot,
            action,
        } = item
        else {
            continue;
        };
        if !matches!(action, UndoAction::Noop) {
            if let Err(err) = check_agent_path_symlinks(*agent, env, path)
                .and_then(|()| verify_snapshot(path, snapshot))
            {
                let _ = writeln!(stderr, "{}: {err}", agent.as_str());
                write_error = true;
                continue;
            }
        }
        let res = match action {
            UndoAction::RemoveFile => fs::remove_file(path)
                .map_err(|err| format!("cannot remove {}: {err}", path.display())),
            UndoAction::RestoreBackup { bytes } | UndoAction::Rewrite { bytes, .. } => {
                write_atomic(path, bytes, *mode)
            }
            UndoAction::Noop => Ok(()),
        };
        if let Err(err) = res {
            let _ = writeln!(stderr, "{}: {err}", agent.as_str());
            write_error = true;
            continue;
        }
        manifest.entries.remove(agent.as_str());
        if let Err(err) = save_manifest(env, &manifest) {
            let _ = writeln!(stderr, "{CLI} setup permission --undo: {err}");
            write_error = true;
            break;
        }
    }

    if options.json {
        let value = json_undo_report("undo", &items, !write_error, write_error);
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_default()
        );
    }

    i32::from(write_error)
}

fn json_undo_report(mode: &str, items: &[UndoItem], undone: bool, has_error: bool) -> Value {
    let entries: Vec<Value> = items
        .iter()
        .map(|item| match item {
            UndoItem::Skipped { agent, reason } => json!({
                "agent": agent.as_str(),
                "status": "skipped",
                "reason": reason,
            }),
            UndoItem::Failed { agent, path, error } => json!({
                "agent": agent.as_str(),
                "path": path.to_string_lossy(),
                "status": "error",
                "error": error,
            }),
            UndoItem::Planned {
                agent,
                path,
                action,
                ..
            } => {
                let status = match action {
                    UndoAction::RemoveFile => "remove",
                    UndoAction::RestoreBackup { .. } => "restore_backup",
                    UndoAction::Rewrite { .. } => "remove_added",
                    UndoAction::Noop => "noop",
                };
                json!({
                    "agent": agent.as_str(),
                    "path": path.to_string_lossy(),
                    "status": status,
                })
            }
        })
        .collect();
    json!({
        "mode": mode,
        "undone": undone,
        "ok": !has_error,
        "agents": entries,
        "known_limits": KNOWN_LIMITS,
    })
}

fn parse_ps_line(line: &str) -> Option<(u32, Vec<String>)> {
    let mut words = line.split_whitespace();
    let parent = words.next()?.parse().ok()?;
    let basename = |word: &str| {
        let name = word.rsplit('/').next().unwrap_or(word);
        name.trim_start_matches('-').to_owned()
    };
    let program = basename(words.next()?);
    let mut names = vec![program.clone()];
    // npm-installed codex runs as a script under node.
    if program == "node" {
        for arg in words {
            if !arg.starts_with('-') {
                names.push(basename(arg));
                break;
            }
        }
    }
    Some((parent, names))
}

fn ancestor_programs() -> Vec<String> {
    // SAFETY: getppid has no preconditions and cannot fail.
    let mut pid = unsafe { libc::getppid() } as u32;
    let mut found = Vec::new();
    for _ in 0..32 {
        if pid <= 1 {
            break;
        }
        let Ok(out) = Command::new("/bin/ps")
            .args(["-ww", "-o", "ppid=,command=", "-p", &pid.to_string()])
            .stderr(Stdio::null())
            .output()
        else {
            break;
        };
        let line = String::from_utf8_lossy(&out.stdout);
        let Some((parent, names)) = parse_ps_line(&line) else {
            break;
        };
        found.extend(names);
        pid = parent;
    }
    found
}

fn current_tab_program() -> Option<String> {
    let socket = crate::cli::socket_path();
    if !crate::is_tab_owner(&socket, var!("TAB_SOCKET")) {
        return None;
    }
    let id = std::env::var(var!("SESSION_ID"))
        .ok()?
        .parse::<u64>()
        .ok()?;
    let reply =
        crate::cli::send_request(&socket, "tab.status", json!({ "session_id": id })).ok()?;
    reply["program"].as_str().map(str::to_owned)
}

pub(crate) fn run_cli<W: Write, E: Write>(
    options: &Options,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        let _ = writeln!(stderr, "Nothing was changed: HOME is not set.");
        return 1;
    };
    let home = PathBuf::from(home);
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let vars: Vec<(String, String)> = std::env::vars().collect();
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    let caller = caller_from_env(&vars, terminal, ancestor_programs(), current_tab_program());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let env = Env {
        home,
        codex_home,
        path: std::env::var_os("PATH").unwrap_or_default(),
        caller,
        channel: crate::instance_name().to_owned(),
        now_secs,
    };
    run(options, &env, &mut io::stdin().lock(), stdout, stderr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ps_line_extracts_direct_and_node_script_names() {
        assert_eq!(
            parse_ps_line("  123 /opt/homebrew/bin/codex --no-daemon"),
            Some((123, vec!["codex".to_owned()]))
        );
        assert_eq!(
            parse_ps_line("456 node --no-warnings /usr/local/bin/codex --help"),
            Some((456, vec!["node".to_owned(), "codex".to_owned()]))
        );
        assert_eq!(
            parse_ps_line("789 -zsh"),
            Some((789, vec!["zsh".to_owned()]))
        );
        assert_eq!(parse_ps_line(""), None);
    }

    #[test]
    fn claude_rules_include_trailing_flag_globs_and_bare_scripts() {
        let allow = claude_allow_rules();
        let ask = claude_ask_rules();
        assert!(allow.contains(&"Bash(./scripts/ci-docs.sh)".to_owned()));
        assert!(allow.contains(&"Bash(./scripts/ci-docs.sh *)".to_owned()));
        assert!(allow.contains(&"Bash(git *)".to_owned()));
        assert!(ask.contains(&"Bash(git tag)".to_owned()));
        assert!(ask.contains(&"Bash(git push * --force)".to_owned()));
        assert!(ask.contains(&"Bash(git push * --force *)".to_owned()));
        assert!(ask.contains(&"Bash(git push * --delete)".to_owned()));
    }

    #[test]
    fn codex_rules_format_is_valid_prefix_rule_lines() {
        let text = codex_rules_text();
        assert!(text.starts_with(CODEX_HEADER));
        assert!(text.contains("prefix_rule(pattern = [\"cargo\"], decision = \"allow\")"));
        assert!(
            text.contains("prefix_rule(pattern = [\"cargo\", \"publish\"], decision = \"prompt\"")
        );
    }

    #[test]
    fn refusal_allows_normal_terminal_user_and_blocks_node_codex_parent() {
        let user = Caller {
            terminal: true,
            ..Caller::default()
        };
        assert_eq!(refusal_reason(&user), None);

        let node_codex = Caller {
            terminal: true,
            parents: vec!["zsh".into(), "node".into(), "codex".into()],
            ..Caller::default()
        };
        assert!(refusal_reason(&node_codex).is_some());
    }
}
