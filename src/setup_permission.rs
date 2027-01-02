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

/// Maximum file size read or written for an agent configuration file (1 MiB).
const MAX_FILE_BYTES: u64 = 1 << 20;

const CODEX_HEADER: &str = concat!(
    "# Managed by ",
    crate::names::cli!(),
    " setup permission (#546)."
);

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

/// Policy version stored in `setup-permission.json`.
/// Records without `version` are treated as version `1` (#546).
pub const POLICY_VERSION: u32 = 2;

/// Known limits stated in both human and JSON output (`docs/setup-permission.md`).
pub const KNOWN_LIMITS: &[&str] = &[
    concat!(
        "An allowed command of Codex runs outside of its sandbox; Codex therefore allows only safe ",
        crate::names::cli!(),
        " commands and read-only gh commands (no git, cargo, scripts, or gh writes)."
    ),
    "agy compares only the start of a command, so trailing flags (`git push origin x --force`), single-tag pushes (`refs/tags/...`, `tag ...`), `--force-with-lease=<value>`, `cargo +<toolchain> publish`, `git diff`/`log`/`show` `--output` and `--ext-diff`, `git fetch --upload-pack`, `git push --exec`/`--receive-pack`, and `git remote -v update` are not caught there.",
    concat!(
        "Joined commands with redirects, full paths, or wrappers like `env git ...` do not match rules; keep ",
        crate::names::cli!(),
        ", gh, and git push as plain standalone commands."
    ),
    "The rules guard against mistakes. They are not a security boundary.",
    "Tabs of agy and Codex have to be started again.",
];

const ALL_AGENTS: &[Agent] = &[Agent::Claude, Agent::Agy, Agent::Codex];
const CLAUDE_AGY: &[Agent] = &[Agent::Claude, Agent::Agy];
const AGY_CODEX: &[Agent] = &[Agent::Agy, Agent::Codex];
const CLAUDE_ONLY: &[Agent] = &[Agent::Claude];

/// Shells, interpreters, and command wrappers that must never appear in the policy
/// and count as wider rules when added by a user.
const FORBIDDEN_PROGRAMS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "python", "python3", "node", "ruby", "perl", "xargs",
    "find", "env", "exec", "sudo", "eval",
];

/// Commands explicitly left out of the policy on purpose so agents decide by
/// their own rules. User-owned allow rules matching any of these count as
/// "allow more" in `--check` (and remain untouched).
const LEFT_OUT_COMMANDS: &[&[&str]] = &[
    &["git", "checkout"],
    &["git", "switch"],
    &["git", "restore"],
    &["git", "rebase"],
    &["git", "merge"],
    &["git", "pull"],
    &["git", "config"],
    &["git", "remote", "add"],
    &["git", "worktree", "add"],
    &["git", "worktree", "remove"],
    &["git", "branch"],
    &[CLI, "tab", "close"],
    &[CLI, "tab", "rename"],
    &[CLI, "ws", "create"],
    &[CLI, "restart"],
    &["gh", "run", "cancel"],
    &["gh", "run", "delete"],
    &["gh", "run", "rerun"],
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
    /// Agents this rule applies to.
    pub agents: &'static [Agent],
    /// Plain-word description shown in `--check` (single source with the rule).
    pub summary: &'static str,
    /// Emit exact `Bash(<joined>)` in Claude Code.
    pub claude_exact: bool,
    /// Emit `Bash(<joined> *)` in Claude Code.
    pub claude_glob: bool,
    /// Extra Claude Code glob patterns matching flags after positional args.
    /// `agy` and Codex only compare command prefixes.
    pub claude_extra: &'static [&'static str],
    pub reason: &'static str,
}

/// Single canonical permission policy across Claude Code, `agy`, and Codex (#578).
const POLICY: &[Rule] = &[
    // --- Allowed, all agents (safe rusterm + read-only gh) ---
    Rule {
        tokens: &[CLI, "msg"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: concat!(
            crate::names::cli!(),
            " messages (send, queue, next, history, withdraw)"
        ),
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Send and manage queued messages between tabs",
    },
    Rule {
        tokens: &[CLI, "ask"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: concat!(crate::names::cli!(), " ask dialog"),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Ask the user a question below the terminal",
    },
    Rule {
        tokens: &[CLI, "help"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: concat!(crate::names::cli!(), " help"),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Read CLI help",
    },
    Rule {
        tokens: &[CLI, "inside"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: concat!(crate::names::cli!(), " tab detection (inside)"),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Check whether running inside a managed tab",
    },
    Rule {
        tokens: &[CLI, "agent", "models"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "list agent models",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List available agent models",
    },
    Rule {
        tokens: &[CLI, "tab", "list"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read tab list, status, output, and wait snapshots",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List tabs",
    },
    Rule {
        tokens: &[CLI, "tab", "status"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read tab list, status, output, and wait snapshots",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Read tab status",
    },
    Rule {
        tokens: &[CLI, "tab", "read"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read tab list, status, output, and wait snapshots",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Read tab terminal output",
    },
    Rule {
        tokens: &[CLI, "tab", "wait"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read tab list, status, output, and wait snapshots",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Wait/snapshot tab state",
    },
    Rule {
        tokens: &[CLI, "ws", "list"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "list and discover workspaces",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List workspaces",
    },
    Rule {
        tokens: &[CLI, "ws", "discover"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "list and discover workspaces",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Discover workspaces",
    },
    Rule {
        tokens: &[CLI, "profile", "current"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read current profile",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Read current profile",
    },
    Rule {
        tokens: &["gh", "pr", "view"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "View a pull request",
    },
    Rule {
        tokens: &["gh", "pr", "list"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List pull requests",
    },
    Rule {
        tokens: &["gh", "pr", "diff"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "View a pull request diff",
    },
    Rule {
        tokens: &["gh", "pr", "checks"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Read pull request checks",
    },
    Rule {
        tokens: &["gh", "pr", "status"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Read pull request status",
    },
    Rule {
        tokens: &["gh", "issue", "view"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "View an issue",
    },
    Rule {
        tokens: &["gh", "issue", "list"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List issues",
    },
    Rule {
        tokens: &["gh", "issue", "status"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Read issue status",
    },
    Rule {
        tokens: &["gh", "run", "view"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "View a GitHub Actions run",
    },
    Rule {
        tokens: &["gh", "run", "list"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List GitHub Actions runs",
    },
    Rule {
        tokens: &["gh", "run", "watch"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Watch a GitHub Actions run",
    },
    Rule {
        tokens: &["gh", "search"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Search GitHub",
    },
    Rule {
        tokens: &["gh", "release", "list"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List GitHub releases",
    },
    Rule {
        tokens: &["gh", "release", "view"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "View a GitHub release",
    },
    Rule {
        tokens: &["gh", "repo", "view"],
        decision: Decision::Allow,
        agents: ALL_AGENTS,
        summary: "read GitHub pull requests, issues, runs, releases, repo, and search",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "View a GitHub repository",
    },
    // --- Allowed, Claude Code and agy only (NOT Codex) ---
    Rule {
        tokens: &["git", "status"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Show working tree status",
    },
    Rule {
        tokens: &["git", "diff"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Show git diffs",
    },
    Rule {
        tokens: &["git", "log"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Show commit logs",
    },
    Rule {
        tokens: &["git", "show"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Show git objects",
    },
    Rule {
        tokens: &["git", "rev-parse"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Resolve git revisions and paths",
    },
    Rule {
        tokens: &["git", "ls-files"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List tracked files",
    },
    Rule {
        tokens: &["git", "ls-tree"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "List tree contents",
    },
    // Left out of agy because `-O` / `--open-files-in-pager` runs arbitrary programs.
    Rule {
        tokens: &["git", "grep"],
        decision: Decision::Allow,
        agents: CLAUDE_ONLY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Search tracked files (Claude asks for -O/--open-files-in-pager/--textconv)",
    },
    // Left out of agy because `--upload-pack` runs arbitrary programs.
    Rule {
        tokens: &["git", "ls-remote"],
        decision: Decision::Allow,
        agents: CLAUDE_ONLY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List remote refs (Claude asks for --upload-pack)",
    },
    Rule {
        tokens: &["git", "blame"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Show line blame",
    },
    Rule {
        tokens: &["git", "merge-base"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Find common ancestors",
    },
    Rule {
        tokens: &["git", "describe"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Describe commits relative to tags",
    },
    Rule {
        tokens: &["git", "cat-file"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Inspect git objects",
    },
    Rule {
        tokens: &["git", "shortlog"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Summarize git log",
    },
    Rule {
        tokens: &["git", "branch", "--show-current"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: false,
        claude_extra: &[],
        reason: "Show current branch name",
    },
    Rule {
        tokens: &["git", "worktree", "list"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "List git worktrees",
    },
    Rule {
        tokens: &["git", "remote", "-v"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "read git history, diffs, status, refs, and worktrees",
        claude_exact: true,
        claude_glob: false,
        claude_extra: &[],
        reason: "List git remotes",
    },
    Rule {
        tokens: &["git", "add"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "stage, commit, fetch, and normal git push",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Stage files",
    },
    Rule {
        tokens: &["git", "commit"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "stage, commit, fetch, and normal git push",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Create a commit",
    },
    Rule {
        tokens: &["git", "fetch"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "stage, commit, fetch, and normal git push",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Fetch remote refs",
    },
    Rule {
        tokens: &["git", "push"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "stage, commit, fetch, and normal git push",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Normal push (ask rules override tags, force push, mirror, prune, delete)",
    },
    Rule {
        tokens: &["gh", "pr", "create"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "create, edit, comment on, and ready pull requests and issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Create a pull request",
    },
    Rule {
        tokens: &["gh", "pr", "edit"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "create, edit, comment on, and ready pull requests and issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Edit a pull request",
    },
    Rule {
        tokens: &["gh", "pr", "comment"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "create, edit, comment on, and ready pull requests and issues",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Comment on a pull request",
    },
    Rule {
        tokens: &["gh", "pr", "ready"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "create, edit, comment on, and ready pull requests and issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Mark a pull request ready for review",
    },
    Rule {
        tokens: &["gh", "issue", "comment"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "create, edit, comment on, and ready pull requests and issues",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Comment on an issue",
    },
    Rule {
        tokens: &["gh", "issue", "create"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "create, edit, comment on, and ready pull requests and issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Create an issue",
    },
    Rule {
        tokens: &["gh", "issue", "edit"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "create, edit, comment on, and ready pull requests and issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Edit an issue",
    },
    Rule {
        tokens: &["./scripts/ci-docs.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository docs check script",
    },
    Rule {
        tokens: &["./scripts/ci-files.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository file classification check script",
    },
    Rule {
        tokens: &["./scripts/ci-gate.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository CI gate script",
    },
    Rule {
        tokens: &["./scripts/ci-names.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository naming check script",
    },
    Rule {
        tokens: &["./scripts/check-app.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository app check script",
    },
    Rule {
        tokens: &["./scripts/check-dmg.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository DMG check script",
    },
    Rule {
        tokens: &["./scripts/release-check.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository release check script",
    },
    Rule {
        tokens: &["./scripts/test-part.sh"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "repository check scripts (./scripts/ci-*, check-*, release-check, test-part)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Repository test runner script",
    },
    Rule {
        tokens: &["cargo"],
        decision: Decision::Allow,
        agents: CLAUDE_AGY,
        summary: "cargo commands except publish",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "All Cargo subcommands except publish (ask rules override publish)",
    },
    // --- Allowed, Claude Code only ---
    Rule {
        tokens: &[CLI, "wt", "new"],
        decision: Decision::Allow,
        agents: CLAUDE_ONLY,
        summary: "open worktrees and tabs without --cmd",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Create a worktree and open a tab",
    },
    Rule {
        tokens: &[CLI, "tab", "open"],
        decision: Decision::Allow,
        agents: CLAUDE_ONLY,
        summary: "open worktrees and tabs without --cmd",
        claude_exact: false,
        claude_glob: true,
        claude_extra: &[],
        reason: "Open a tab (ask rules override --cmd)",
    },
    // --- Ask first, all agents (beats allow in all three agents) ---
    Rule {
        tokens: &[CLI, "tty"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: concat!(
            crate::names::cli!(),
            " tty, tab send, setup, update, and upgrade"
        ),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Starting an arbitrary foreground command in a tab",
    },
    Rule {
        tokens: &[CLI, "tab", "send"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: concat!(
            crate::names::cli!(),
            " tty, tab send, setup, update, and upgrade"
        ),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Typing directly into another tab",
    },
    Rule {
        tokens: &[CLI, "setup"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: concat!(
            crate::names::cli!(),
            " tty, tab send, setup, update, and upgrade"
        ),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: concat!("Changing ", crate::names::app!(), " setup or permissions"),
    },
    Rule {
        tokens: &["gh", "api"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "raw GitHub API calls (gh api)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Arbitrary GitHub API requests",
    },
    // --- Ask first, agy and Codex only (prefix match cannot catch --cmd) ---
    Rule {
        tokens: &[CLI, "tab", "open"],
        decision: Decision::Ask,
        agents: AGY_CODEX,
        summary: concat!(crate::names::cli!(), " tab open (may carry --cmd)"),
        claude_exact: false,
        claude_glob: false,
        claude_extra: &[],
        reason: "Opening a tab may pass --cmd to run any command",
    },
    // --- Ask first, Claude Code only (flag forms inside allowed commands) ---
    Rule {
        tokens: &[CLI, "tab", "open", "--cmd"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: concat!(crate::names::cli!(), " tab open with --cmd"),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            concat!(crate::names::cli!(), " tab open --cmd=*"),
            concat!(crate::names::cli!(), " tab open * --cmd"),
            concat!(crate::names::cli!(), " tab open * --cmd *"),
            concat!(crate::names::cli!(), " tab open * --cmd=*"),
        ],
        reason: "Opening a tab with --cmd runs an arbitrary command",
    },
    Rule {
        tokens: &["git", "grep", "-O"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git grep -O*",
            "git grep * -O",
            "git grep * -O*",
            "git grep --open-files-in-pager",
            "git grep --open-files-in-pager *",
            "git grep --open-files-in-pager=*",
            "git grep * --open-files-in-pager",
            "git grep * --open-files-in-pager=*",
            "git grep --textconv",
            "git grep --textconv *",
            "git grep * --textconv",
            "git grep * --textconv *",
        ],
        reason: "git grep with -O/--open-files-in-pager/--textconv can execute commands",
    },
    Rule {
        tokens: &["git", "diff", "--output"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git diff --output=*",
            "git diff * --output",
            "git diff * --output *",
            "git diff * --output=*",
            "git diff --ext-diff",
            "git diff --ext-diff *",
            "git diff * --ext-diff",
            "git diff * --ext-diff *",
            "git diff --textconv",
            "git diff --textconv *",
            "git diff * --textconv",
            "git diff * --textconv *",
        ],
        reason: "git diff with --output/--ext-diff/--textconv can write files or run commands",
    },
    Rule {
        tokens: &["git", "log", "--output"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git log --output=*",
            "git log * --output",
            "git log * --output *",
            "git log * --output=*",
            "git log --ext-diff",
            "git log --ext-diff *",
            "git log * --ext-diff",
            "git log * --ext-diff *",
            "git log --textconv",
            "git log --textconv *",
            "git log * --textconv",
            "git log * --textconv *",
        ],
        reason: "git log with --output/--ext-diff/--textconv can write files or run commands",
    },
    Rule {
        tokens: &["git", "show", "--output"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git show --output=*",
            "git show * --output",
            "git show * --output *",
            "git show * --output=*",
            "git show --ext-diff",
            "git show --ext-diff *",
            "git show * --ext-diff",
            "git show * --ext-diff *",
            "git show --textconv",
            "git show --textconv *",
            "git show * --textconv",
            "git show * --textconv *",
        ],
        reason: "git show with --output/--ext-diff/--textconv can write files or run commands",
    },
    Rule {
        tokens: &["git", "ls-remote", "--upload-pack"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git ls-remote --upload-pack=*",
            "git ls-remote * --upload-pack",
            "git ls-remote * --upload-pack *",
            "git ls-remote * --upload-pack=*",
        ],
        reason: "git ls-remote --upload-pack can execute arbitrary programs",
    },
    Rule {
        tokens: &["git", "fetch", "--upload-pack"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git fetch --upload-pack=*",
            "git fetch * --upload-pack",
            "git fetch * --upload-pack *",
            "git fetch * --upload-pack=*",
        ],
        reason: "git fetch --upload-pack can execute arbitrary programs",
    },
    Rule {
        tokens: &["git", "push", "--exec"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git push --exec=*",
            "git push * --exec",
            "git push * --exec *",
            "git push * --exec=*",
            "git push --receive-pack",
            "git push --receive-pack *",
            "git push --receive-pack=*",
            "git push * --receive-pack",
            "git push * --receive-pack *",
            "git push * --receive-pack=*",
        ],
        reason: "git push --exec/--receive-pack can execute arbitrary programs",
    },
    Rule {
        tokens: &["git", "cat-file", "--textconv"],
        decision: Decision::Ask,
        agents: CLAUDE_ONLY,
        summary: "git commands with flags that write files or run programs",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git cat-file * --textconv",
            "git cat-file * --textconv *",
            "git cat-file --filters",
            "git cat-file --filters *",
            "git cat-file * --filters",
            "git cat-file * --filters *",
        ],
        reason: "git cat-file --textconv/--filters can execute filter programs",
    },
    // --- Existing #546 ask rules (all agents) ---
    Rule {
        tokens: &["git", "tag"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "git tags and tag pushes",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Creating, deleting, or editing git tags",
    },
    Rule {
        tokens: &["git", "push", "--tags"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "git tags and tag pushes",
        claude_exact: true,
        claude_glob: true,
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
        agents: ALL_AGENTS,
        summary: "git tags and tag pushes",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git push * --follow-tags", "git push * --follow-tags *"],
        reason: "Pushing commits with tags",
    },
    Rule {
        tokens: &["gh", "release", "create"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "creating, editing, or deleting releases and DMG/draft scripts",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Creating a GitHub release",
    },
    Rule {
        tokens: &["gh", "release", "edit"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "creating, editing, or deleting releases and DMG/draft scripts",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Editing a GitHub release",
    },
    Rule {
        tokens: &["gh", "release", "delete"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "creating, editing, or deleting releases and DMG/draft scripts",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Deleting a GitHub release",
    },
    Rule {
        tokens: &["gh", "release", "upload"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "creating, editing, or deleting releases and DMG/draft scripts",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Uploading release assets",
    },
    Rule {
        tokens: &["gh", "release", "delete-asset"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "creating, editing, or deleting releases and DMG/draft scripts",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Deleting release assets",
    },
    Rule {
        tokens: &["./scripts/draft-release.sh"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "creating, editing, or deleting releases and DMG/draft scripts",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Creating a draft release",
    },
    Rule {
        tokens: &["./scripts/package-dmg.sh"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "creating, editing, or deleting releases and DMG/draft scripts",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Packaging a release DMG",
    },
    Rule {
        tokens: &["gh", "workflow", "run"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "triggering GitHub Actions workflows",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Triggering a GitHub Actions workflow",
    },
    Rule {
        tokens: &["cargo", "publish"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "publishing crates (cargo publish)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["cargo +* publish", "cargo +* publish *"],
        reason: "Publishing a crate",
    },
    Rule {
        tokens: &[CLI, "update"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: concat!(
            crate::names::cli!(),
            " tty, tab send, setup, update, and upgrade"
        ),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: concat!("Installing a ", crate::names::app!(), " update"),
    },
    Rule {
        tokens: &[CLI, "upgrade"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: concat!(
            crate::names::cli!(),
            " tty, tab send, setup, update, and upgrade"
        ),
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: concat!("Installing a ", crate::names::app!(), " upgrade"),
    },
    Rule {
        tokens: &["./scripts/bundle-app.sh"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "installing the app bundle or creating signing identities",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Building and installing the app bundle",
    },
    Rule {
        tokens: &["scripts/bundle-app.sh"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "installing the app bundle or creating signing identities",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Building and installing the app bundle",
    },
    Rule {
        tokens: &["./scripts/create-signing-identity.sh"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "installing the app bundle or creating signing identities",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Creating a code-signing identity",
    },
    Rule {
        tokens: &["gh", "pr", "merge"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "merging or closing pull requests and closing or deleting issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Merging a pull request",
    },
    Rule {
        tokens: &["gh", "pr", "close"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "merging or closing pull requests and closing or deleting issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Closing a pull request",
    },
    Rule {
        tokens: &["git", "reset", "--hard"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "destructive local cleanup (reset --hard, clean, branch -D, stash clear)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git reset * --hard", "git reset * --hard *"],
        reason: "Discarding local commits and working tree changes",
    },
    Rule {
        tokens: &["git", "clean"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "destructive local cleanup (reset --hard, clean, branch -D, stash clear)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Removing untracked files",
    },
    Rule {
        tokens: &["git", "branch", "-D"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "destructive local cleanup (reset --hard, clean, branch -D, stash clear)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git branch * -D", "git branch * -D *"],
        reason: "Force-deleting a local branch",
    },
    Rule {
        tokens: &["git", "branch", "--delete", "--force"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "destructive local cleanup (reset --hard, clean, branch -D, stash clear)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git branch * --delete * --force",
            "git branch * --delete * --force *",
        ],
        reason: "Force-deleting a local branch",
    },
    Rule {
        tokens: &["git", "branch", "--force", "--delete"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "destructive local cleanup (reset --hard, clean, branch -D, stash clear)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git branch * --force * --delete",
            "git branch * --force * --delete *",
        ],
        reason: "Force-deleting a local branch",
    },
    Rule {
        tokens: &["git", "stash", "clear"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "destructive local cleanup (reset --hard, clean, branch -D, stash clear)",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Clearing all git stashes",
    },
    Rule {
        tokens: &["gh", "issue", "close"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "merging or closing pull requests and closing or deleting issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Closing an issue",
    },
    Rule {
        tokens: &["gh", "issue", "delete"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "merging or closing pull requests and closing or deleting issues",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[],
        reason: "Deleting an issue",
    },
    Rule {
        tokens: &["git", "push", "--mirror"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git push * --mirror", "git push * --mirror *"],
        reason: "Mirror-pushing all refs including tags and deletions",
    },
    Rule {
        tokens: &["git", "push", "--prune"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git push * --prune", "git push * --prune *"],
        reason: "Pruning remote branches on push",
    },
    Rule {
        tokens: &["git", "push", "--force"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git push * --force", "git push * --force *"],
        reason: "Force-pushing a branch",
    },
    Rule {
        tokens: &["git", "push", "--force-with-lease"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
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
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &[
            "git push * --force-if-includes",
            "git push * --force-if-includes *",
        ],
        reason: "Force-pushing a branch with force-if-includes",
    },
    Rule {
        tokens: &["git", "push", "-f"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git push * -f", "git push * -f *"],
        reason: "Force-pushing a branch",
    },
    Rule {
        tokens: &["git", "push", "--delete"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
        claude_extra: &["git push * --delete", "git push * --delete *"],
        reason: "Deleting a remote branch",
    },
    Rule {
        tokens: &["git", "push", "-d"],
        decision: Decision::Ask,
        agents: ALL_AGENTS,
        summary: "force push, mirror, prune, and remote branch deletion",
        claude_exact: true,
        claude_glob: true,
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

/// Resolves `CODEX_HOME` to an absolute path before use or storage.
/// Empty or missing values default to `<home>/.codex`; relative paths are
/// joined against `cwd` so separate projects with `CODEX_HOME=.codex` get
/// distinct manifest entries.
pub fn resolve_codex_home(raw: Option<&OsStr>, home: &Path, cwd: &Path) -> PathBuf {
    let Some(raw) = raw.filter(|v| !v.is_empty()) else {
        return home.join(".codex");
    };
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn effective_codex_home(env: &Env) -> PathBuf {
    if env.codex_home.is_absolute() {
        env.codex_home.clone()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&env.codex_home))
            .unwrap_or_else(|_| env.codex_home.clone())
    }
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
            Self::Codex => effective_codex_home(env).join(format!("rules/{}.rules", env.channel)),
        }
    }

    fn base_dir(self, env: &Env) -> PathBuf {
        match self {
            Self::Claude | Self::Agy => env.home.clone(),
            Self::Codex => {
                let codex_home = effective_codex_home(env);
                if codex_home.starts_with(&env.home) {
                    env.home.clone()
                } else {
                    codex_home
                }
            }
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
    pub verbose: bool,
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
    /// Policy version. Missing (`None`) means version `1` (#546).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    #[serde(default)]
    entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestEntry {
    path: String,
    #[serde(default)]
    base_dir: Option<String>,
    existed: bool,
    #[serde(default)]
    backup_path: Option<String>,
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

fn manifest_entry_key(manifest: &Manifest, agent: Agent, path: &Path) -> String {
    let path_str = path.to_string_lossy();
    let prefix = format!("{}:", agent.as_str());
    if let Some((key, _)) = manifest.entries.iter().find(|(k, e)| {
        (k.as_str() == agent.as_str() || k.starts_with(&prefix)) && e.path == path_str
    }) {
        return key.clone();
    }
    if !manifest.entries.contains_key(agent.as_str()) {
        agent.as_str().to_owned()
    } else {
        format!("{prefix}{path_str}")
    }
}

fn manifest_keys_for_agent(manifest: &Manifest, agent: Agent) -> Vec<String> {
    let prefix = format!("{}:", agent.as_str());
    manifest
        .entries
        .keys()
        .filter(|k| k.as_str() == agent.as_str() || k.starts_with(&prefix))
        .cloned()
        .collect()
}

fn find_manifest_entry<'a>(
    manifest: &'a Manifest,
    agent: Agent,
    path: &Path,
) -> Option<&'a ManifestEntry> {
    let path_str = path.to_string_lossy();
    let prefix = format!("{}:", agent.as_str());
    manifest
        .entries
        .iter()
        .find(|(k, e)| {
            (k.as_str() == agent.as_str() || k.starts_with(&prefix)) && e.path == path_str
        })
        .map(|(_, e)| e)
}

fn remove_by_count_vec(dst: &mut Vec<String>, drop_a: &[String], drop_b: &[String]) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for item in drop_a.iter().chain(drop_b.iter()) {
        *counts.entry(item.as_str()).or_insert(0) += 1;
    }
    dst.retain(|item| {
        if let Some(c) = counts.get_mut(item.as_str()) {
            if *c > 0 {
                *c -= 1;
                return false;
            }
        }
        true
    });
}

fn retain_not_in(dst: &mut Vec<String>, drop_a: &[String], drop_b: &[String]) {
    remove_by_count_vec(dst, drop_a, drop_b);
}

struct ManifestRemovals<'a> {
    allow: &'a [String],
    ask: &'a [String],
    lines: &'a [String],
    dropped_allow: &'a [String],
    dropped_ask: &'a [String],
    dropped_lines: &'a [String],
}

fn merge_manifest_entry(
    existing: Option<&ManifestEntry>,
    fresh: ManifestEntry,
    removals: ManifestRemovals<'_>,
) -> ManifestEntry {
    let Some(prev) = existing else {
        return fresh;
    };
    if prev.path != fresh.path {
        return fresh;
    }
    let mut merged = prev.clone();
    merged.base_dir = prev.base_dir.clone().or(fresh.base_dir);
    merged.backup_path = prev.backup_path.clone().or(fresh.backup_path);
    merged.added_header |= fresh.added_header;
    retain_not_in(
        &mut merged.added_allow,
        removals.allow,
        removals.dropped_allow,
    );
    retain_not_in(&mut merged.added_ask, removals.ask, removals.dropped_ask);
    retain_not_in(
        &mut merged.added_lines,
        removals.lines,
        removals.dropped_lines,
    );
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
        " setup permission --check [--agent claude|agy|codex] [--verbose] [--json]\n",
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

fn plain_word_summaries(agent: Agent, decision: Decision) -> Vec<&'static str> {
    let mut out = Vec::new();
    for rule in POLICY
        .iter()
        .filter(|r| r.decision == decision && r.agents.contains(&agent))
    {
        if !out.contains(&rule.summary) {
            out.push(rule.summary);
        }
    }
    out
}

fn extract_allow_rule_tokens(agent: Agent, raw: &str) -> Option<Vec<String>> {
    match agent {
        Agent::Claude => {
            let inner = raw.strip_prefix("Bash(")?.strip_suffix(')')?.trim();
            if inner.is_empty() || inner == "*" {
                return Some(Vec::new());
            }
            let stripped = inner
                .strip_suffix(" *")
                .or_else(|| inner.strip_suffix(":*"))
                .unwrap_or(inner)
                .trim();
            if stripped.is_empty() || stripped == "*" {
                return Some(Vec::new());
            }
            Some(
                stripped
                    .split_whitespace()
                    .take_while(|t| *t != "*")
                    .map(str::to_owned)
                    .collect(),
            )
        }
        Agent::Agy => {
            let inner = raw.strip_prefix("command(")?.strip_suffix(')')?.trim();
            if inner.is_empty() || inner == "*" {
                return Some(Vec::new());
            }
            Some(inner.split_whitespace().map(str::to_owned).collect())
        }
        Agent::Codex => {
            let trimmed = raw.trim();
            if !trimmed.starts_with("prefix_rule(") || !trimmed.contains("decision = \"allow\"") {
                return None;
            }
            let start = trimmed.find("pattern = [")? + "pattern = [".len();
            let end = trimmed[start..].find(']')? + start;
            let json_arr = format!("[{}]", &trimmed[start..end]);
            serde_json::from_str::<Vec<String>>(&json_arr).ok()
        }
    }
}

fn is_prefix_of(prefix: &[&str], full: &[&str]) -> bool {
    prefix.len() <= full.len() && full[..prefix.len()] == *prefix
}

fn is_strict_prefix_of(prefix: &[&str], full: &[&str]) -> bool {
    prefix.len() < full.len() && full[..prefix.len()] == *prefix
}

/// Returns true when a user-owned allow rule matches something that the policy
/// asks for or leaves out as a whole (for example a whole `gh`, `git`, `rusterm`,
/// `cargo` in Codex, or a shell/interpreter/wrapper).
fn is_wider_allow_rule(
    agent: Agent,
    raw: &str,
    current_allow: &BTreeSet<String>,
    recorded_allow: &BTreeSet<String>,
) -> bool {
    let trimmed = raw.trim();
    if current_allow.contains(trimmed) || recorded_allow.contains(trimmed) {
        return false;
    }
    let Some(tokens_owned) = extract_allow_rule_tokens(agent, trimmed) else {
        return false;
    };
    if tokens_owned.is_empty() {
        return true;
    }
    let tokens: Vec<&str> = tokens_owned.iter().map(String::as_str).collect();
    if FORBIDDEN_PROGRAMS.contains(&tokens[0]) {
        return true;
    }
    for left_out in LEFT_OUT_COMMANDS {
        if is_prefix_of(left_out, &tokens) || is_prefix_of(&tokens, left_out) {
            return true;
        }
    }
    for rule in POLICY {
        if rule.agents.contains(&agent) {
            if rule.decision == Decision::Ask && is_prefix_of(&tokens, rule.tokens) {
                return true;
            }
            if is_strict_prefix_of(&tokens, rule.tokens) {
                return true;
            }
        } else {
            // A rule allowed for other agents or asked for other agents (e.g.
            // `cargo` in Codex, `git` in Codex, `git grep` in agy).
            if is_prefix_of(&tokens, rule.tokens) {
                return true;
            }
        }
    }
    false
}

fn claude_rules_for(decision: Decision) -> Vec<String> {
    let mut out = Vec::new();
    for rule in POLICY
        .iter()
        .filter(|r| r.decision == decision && r.agents.contains(&Agent::Claude))
    {
        let joined = rule.tokens.join(" ");
        if rule.claude_exact {
            push_unique(&mut out, format!("Bash({joined})"));
        }
        if rule.claude_glob {
            push_unique(&mut out, format!("Bash({joined} *)"));
        }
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
    for rule in POLICY
        .iter()
        .filter(|r| r.decision == decision && r.agents.contains(&Agent::Agy))
    {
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
    POLICY
        .iter()
        .filter(|r| r.agents.contains(&Agent::Codex))
        .map(codex_rule_line)
        .collect()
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
    let mut verbose = false;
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
            "--verbose" => {
                verbose = true;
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
        verbose,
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

fn find_executable(name: &str, path_env: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path_env)
        .map(|dir| dir.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

fn agent_installed(agent: Agent, path_env: &OsStr) -> bool {
    find_executable(agent.as_str(), path_env).is_some()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSnapshot {
    existed: bool,
    dev: u64,
    ino: u64,
    mode: u32,
    sha256: Option<String>,
}

fn missing_snapshot() -> FileSnapshot {
    FileSnapshot {
        existed: false,
        dev: 0,
        ino: 0,
        mode: 0,
        sha256: None,
    }
}

enum ExistingFile {
    Missing,
    Present {
        bytes: Vec<u8>,
        mode: u32,
        snapshot: FileSnapshot,
    },
}

/// Checks every path component strictly beneath `base`. Refuses if `path` is
/// not beneath `base` or if any component inside `base` is a symlink.
fn check_no_symlinks_under(base: &Path, path: &Path) -> Result<(), String> {
    let rel = path.strip_prefix(base).map_err(|_| {
        format!(
            "refusing to touch {} outside base directory {}",
            path.display(),
            base.display()
        )
    })?;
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
    let mode = meta.permissions().mode() & 0o777;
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
        mode,
        sha256: Some(sha256_hex(&bytes)),
    };
    Ok(ExistingFile::Present {
        bytes,
        mode,
        snapshot,
    })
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

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err(format!("invalid path {}", path.display()));
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(parent) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write through symlink parent directory: {}",
                parent.display()
            ));
        }
        if !meta.file_type().is_dir() {
            return Err(format!(
                "parent path is not a directory: {}",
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

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<FileSnapshot, String> {
    ensure_parent_dir(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid path {}", path.display()))?;
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("config");
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (tmp_path, mut tmp_file) = loop {
        let candidate = parent.join(format!(".{file_name}.{CLI}-tmp-{pid}-{attempt}"));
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
            .map_err(|err| format!("cannot replace {}: {err}", path.display()))?;
        let meta = fs::symlink_metadata(path)
            .map_err(|err| format!("cannot inspect {}: {err}", path.display()))?;
        Ok(FileSnapshot {
            existed: true,
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.permissions().mode() & 0o777,
            sha256: Some(sha256_hex(bytes)),
        })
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
            format!("{file_name}.{CLI}-bak.{now_secs}")
        } else {
            format!("{file_name}.{CLI}-bak.{now_secs}.{seq}")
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

fn load_manifest_with_snapshot(
    env: &Env,
    writable: bool,
) -> Result<(Manifest, FileSnapshot, u32), String> {
    let path = manifest_path(env);
    check_no_symlinks_under(&env.home, &path)?;
    if writable {
        match read_checked(&path)? {
            ExistingFile::Missing => Ok((Manifest::default(), missing_snapshot(), 0o600)),
            ExistingFile::Present {
                bytes,
                mode,
                snapshot,
            } => {
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| format!("manifest {} is not valid UTF-8", path.display()))?;
                let manifest: Manifest = serde_json::from_str(text).map_err(|err| {
                    format!("manifest {} is not valid JSON: {err}", path.display())
                })?;
                Ok((manifest, snapshot, mode))
            }
        }
    } else {
        match read_checked_readonly(&path)? {
            None => Ok((Manifest::default(), missing_snapshot(), 0o600)),
            Some(bytes) => {
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| format!("manifest {} is not valid UTF-8", path.display()))?;
                let manifest: Manifest = serde_json::from_str(text).map_err(|err| {
                    format!("manifest {} is not valid JSON: {err}", path.display())
                })?;
                let snap = FileSnapshot {
                    existed: true,
                    dev: 0,
                    ino: 0,
                    mode: 0o600,
                    sha256: Some(sha256_hex(&bytes)),
                };
                Ok((manifest, snap, 0o600))
            }
        }
    }
}

fn save_manifest_checked(
    env: &Env,
    manifest: &Manifest,
    expected: &mut FileSnapshot,
    mode: u32,
) -> Result<(), String> {
    let path = manifest_path(env);
    check_no_symlinks_under(&env.home, &path)?;
    verify_snapshot(&path, expected)?;
    if manifest.entries.is_empty() {
        if expected.existed {
            fs::remove_file(&path)
                .map_err(|err| format!("cannot remove manifest {}: {err}", path.display()))?;
            *expected = missing_snapshot();
        }
        return Ok(());
    }
    let mut bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|err| format!("cannot serialize manifest: {err}"))?;
    bytes.push(b'\n');
    let next_snap = write_atomic(&path, &bytes, mode)?;
    *expected = next_snap;
    Ok(())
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

/// Validates a Codex `.rules` file with the installed `codex` binary itself
/// using an isolated temporary `HOME` and `CODEX_HOME`.
fn validate_codex_file(rules_file: &Path, path_env: &OsStr, label: &str) -> Result<(), String> {
    let Some(codex_bin) = find_executable("codex", path_env) else {
        return Err(format!(
            "cannot validate {label}: codex executable not found on PATH"
        ));
    };
    let tmp_dir = std::env::temp_dir().join(format!(
        "{CLI}-codex-check-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = fs::remove_dir_all(&tmp_dir);
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(&tmp_dir)
        .map_err(|err| format!("cannot create temporary directory for codex check: {err}"))?;
    let out = Command::new(codex_bin)
        .env("HOME", &tmp_dir)
        .env("CODEX_HOME", &tmp_dir)
        .args(["execpolicy", "check", "--rules"])
        .arg(rules_file)
        .args(["--", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    let _ = fs::remove_dir_all(&tmp_dir);
    match out {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let err = String::from_utf8_lossy(&output.stderr);
            let msg = err.trim();
            if msg.is_empty() {
                Err(format!("codex rejected {label} (exit {})", output.status))
            } else {
                Err(format!("codex rejected {label}: {msg}"))
            }
        }
        Err(err) => Err(format!("cannot run codex to validate {label}: {err}")),
    }
}

fn validate_codex_bytes(bytes: &[u8], path_env: &OsStr, label: &str) -> Result<(), String> {
    let tmp_file = std::env::temp_dir().join(format!(
        "{CLI}-codex-candidate-{}-{}.rules",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_file)
        .map_err(|err| format!("cannot create temp rules file for codex check: {err}"))?;
    let write_res = file
        .write_all(bytes)
        .map_err(|err| format!("cannot write temp rules file for codex check: {err}"));
    drop(file);
    let res = write_res.and_then(|()| validate_codex_file(&tmp_file, path_env, label));
    let _ = fs::remove_file(&tmp_file);
    res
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

struct JsonPlan {
    agent: Agent,
    base_dir: PathBuf,
    path: PathBuf,
    existed: bool,
    original_bytes: Option<Vec<u8>>,
    snapshot: FileSnapshot,
    mode: u32,
    new_bytes: Vec<u8>,
    added_allow: Vec<String>,
    added_ask: Vec<String>,
    removed_allow: Vec<String>,
    removed_ask: Vec<String>,
    dropped_allow: Vec<String>,
    dropped_ask: Vec<String>,
    wider_rules: Vec<String>,
    created_permissions_obj: bool,
    created_allow_arr: bool,
    created_ask_arr: bool,
}

fn plan_json_apply(
    agent: Agent,
    env: &Env,
    allow_want: &[String],
    ask_want: &[String],
    recorded: Option<&ManifestEntry>,
    writable: bool,
) -> Result<JsonPlan, String> {
    let base_dir = agent.base_dir(env);
    let path = agent.config_path(env);
    check_no_symlinks_under(&base_dir, &path)?;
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
                    mode: 0o600,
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

    let existing_allow_vec: Vec<String> = validate_string_array(perms, "allow", &path)?
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let existing_allow: BTreeSet<String> = existing_allow_vec.iter().cloned().collect();
    let existing_ask: BTreeSet<String> = validate_string_array(perms, "ask", &path)?
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let _ = validate_string_array(perms, "deny", &path)?;

    let allow_want_set: BTreeSet<&str> = allow_want.iter().map(String::as_str).collect();
    let ask_want_set: BTreeSet<&str> = ask_want.iter().map(String::as_str).collect();
    let recorded_allow_set: BTreeSet<String> = recorded
        .map(|e| e.added_allow.iter().cloned().collect())
        .unwrap_or_default();

    // Old Rusterm-added rules that are no longer in the current policy.
    // Remove at most the recorded count so duplicate user-added rules survive.
    let mut allow_present_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &existing_allow_vec {
        *allow_present_counts.entry(r.as_str()).or_insert(0) += 1;
    }
    let existing_ask_vec: Vec<String> = validate_string_array(perms, "ask", &path)?
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut ask_present_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &existing_ask_vec {
        *ask_present_counts.entry(r.as_str()).or_insert(0) += 1;
    }
    let mut removed_allow = Vec::new();
    let mut dropped_allow = Vec::new();
    let mut removed_ask = Vec::new();
    let mut dropped_ask = Vec::new();
    if let Some(entry) = recorded {
        for r in &entry.added_allow {
            if !allow_want_set.contains(r.as_str()) {
                let avail = allow_present_counts.get_mut(r.as_str());
                if let Some(c) = avail.filter(|c| **c > 0) {
                    *c -= 1;
                    removed_allow.push(r.clone());
                } else {
                    dropped_allow.push(r.clone());
                }
            }
        }
        for r in &entry.added_ask {
            if !ask_want_set.contains(r.as_str()) {
                let avail = ask_present_counts.get_mut(r.as_str());
                if let Some(c) = avail.filter(|c| **c > 0) {
                    *c -= 1;
                    removed_ask.push(r.clone());
                } else {
                    dropped_ask.push(r.clone());
                }
            }
        }
    }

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

    let allow_want_owned: BTreeSet<String> = allow_want.iter().cloned().collect();
    let wider_rules: Vec<String> = existing_allow_vec
        .iter()
        .filter(|r| is_wider_allow_rule(agent, r, &allow_want_owned, &recorded_allow_set))
        .cloned()
        .collect();

    let created_allow_arr = !perms.contains_key("allow");
    let created_ask_arr = !perms.contains_key("ask");

    if !removed_allow.is_empty() {
        let mut rm_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &removed_allow {
            *rm_counts.entry(r.as_str()).or_insert(0) += 1;
        }
        if let Some(arr) = perms.get_mut("allow").and_then(Value::as_array_mut) {
            arr.retain(|v| {
                if let Some(s) = v.as_str() {
                    if let Some(c) = rm_counts.get_mut(s) {
                        if *c > 0 {
                            *c -= 1;
                            return false;
                        }
                    }
                }
                true
            });
        }
    }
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
    if !removed_ask.is_empty() {
        let mut rm_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &removed_ask {
            *rm_counts.entry(r.as_str()).or_insert(0) += 1;
        }
        if let Some(arr) = perms.get_mut("ask").and_then(Value::as_array_mut) {
            arr.retain(|v| {
                if let Some(s) = v.as_str() {
                    if let Some(c) = rm_counts.get_mut(s) {
                        if *c > 0 {
                            *c -= 1;
                            return false;
                        }
                    }
                }
                true
            });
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
    if !added_allow.is_empty()
        || !added_ask.is_empty()
        || !removed_allow.is_empty()
        || !removed_ask.is_empty()
    {
        check_output_size(&new_bytes, &path)?;
    }

    Ok(JsonPlan {
        agent,
        base_dir,
        path,
        existed,
        original_bytes,
        snapshot,
        mode,
        new_bytes,
        added_allow,
        added_ask,
        removed_allow,
        removed_ask,
        dropped_allow,
        dropped_ask,
        wider_rules,
        created_permissions_obj,
        created_allow_arr,
        created_ask_arr,
    })
}

struct CodexPlan {
    base_dir: PathBuf,
    path: PathBuf,
    existed: bool,
    original_bytes: Option<Vec<u8>>,
    snapshot: FileSnapshot,
    mode: u32,
    new_bytes: Vec<u8>,
    added_lines: Vec<String>,
    removed_lines: Vec<String>,
    dropped_lines: Vec<String>,
    wider_rules: Vec<String>,
    added_header: bool,
}

fn plan_codex_apply(
    env: &Env,
    recorded: Option<&ManifestEntry>,
    writable: bool,
) -> Result<CodexPlan, String> {
    let base_dir = Agent::Codex.base_dir(env);
    let path = Agent::Codex.config_path(env);
    check_no_symlinks_under(&base_dir, &path)?;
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
                    mode: 0o600,
                    sha256: Some(sha256_hex(&bytes)),
                };
                (true, Some(bytes), 0o600, snap)
            }
        }
    };

    let existing_text = match &original_bytes {
        None => String::new(),
        Some(bytes) => {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| format!("{} is not valid UTF-8", path.display()))?
                .to_owned();
            validate_codex_file(&path, &env.path, &path.display().to_string())?;
            text
        }
    };

    let existing_lines: BTreeSet<&str> = existing_text.lines().map(str::trim).collect();
    let want_lines = codex_policy_lines();
    let want_set: BTreeSet<&str> = want_lines.iter().map(String::as_str).collect();
    let recorded_allow_set: BTreeSet<String> = recorded
        .map(|e| {
            e.added_lines
                .iter()
                .filter(|l| l.contains("decision = \"allow\""))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let mut line_present_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for l in existing_text.lines().map(str::trim) {
        *line_present_counts.entry(l).or_insert(0) += 1;
    }
    let mut removed_lines = Vec::new();
    let mut dropped_lines = Vec::new();
    if let Some(entry) = recorded {
        for l in &entry.added_lines {
            if !want_set.contains(l.as_str()) {
                let avail = line_present_counts.get_mut(l.as_str());
                if let Some(c) = avail.filter(|c| **c > 0) {
                    *c -= 1;
                    removed_lines.push(l.clone());
                } else {
                    dropped_lines.push(l.clone());
                }
            }
        }
    }

    let added_lines: Vec<String> = want_lines
        .iter()
        .filter(|line| !existing_lines.contains(line.as_str()))
        .cloned()
        .collect();

    let allow_want_owned: BTreeSet<String> = want_lines
        .iter()
        .filter(|l| l.contains("decision = \"allow\""))
        .cloned()
        .collect();
    let wider_rules: Vec<String> = existing_text
        .lines()
        .map(str::trim)
        .filter(|l| is_wider_allow_rule(Agent::Codex, l, &allow_want_owned, &recorded_allow_set))
        .map(str::to_owned)
        .collect();

    let eol = if existing_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut new_text = if removed_lines.is_empty() {
        existing_text
    } else {
        let mut rm_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for l in &removed_lines {
            *rm_counts.entry(l.as_str()).or_insert(0) += 1;
        }
        existing_text
            .split_inclusive('\n')
            .filter(|chunk| {
                if let Some(c) = rm_counts.get_mut(chunk.trim()) {
                    if *c > 0 {
                        *c -= 1;
                        return false;
                    }
                }
                true
            })
            .collect()
    };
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
    if !added_lines.is_empty() || !removed_lines.is_empty() {
        check_output_size(&new_bytes, &path)?;
        validate_codex_bytes(&new_bytes, &env.path, "new Codex rules")?;
    }

    Ok(CodexPlan {
        base_dir,
        path,
        existed,
        original_bytes,
        snapshot,
        mode,
        new_bytes,
        added_lines,
        removed_lines,
        dropped_lines,
        wider_rules,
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
        wider_rules: Vec<String>,
    },
    Json(JsonPlan),
    Codex(CodexPlan),
}

enum UndoAction {
    RemoveFile,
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
        key: String,
        base_dir: PathBuf,
        path: PathBuf,
        mode: u32,
        snapshot: FileSnapshot,
        backup_path: Option<String>,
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
    let mut removed_header = false;
    for chunk in text.split_inclusive('\n') {
        let trimmed = chunk.trim();
        if remove.contains(trimmed) {
            removed_count += 1;
        } else if remove_header && trimmed == CODEX_HEADER {
            removed_header = true;
        } else {
            kept.push(chunk);
        }
    }
    let has_user_text = kept
        .iter()
        .any(|line| !line.trim().is_empty() && line.trim() != CODEX_HEADER);
    if !entry.existed && !has_user_text {
        return Ok(UndoAction::RemoveFile);
    }
    if removed_count == 0 && !removed_header {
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

fn print_check_sections<W: Write>(
    out: &mut W,
    agent: Agent,
    wider_rules: &[String],
    verbose: bool,
) {
    let allow_words = plain_word_summaries(agent, Decision::Allow);
    let ask_words = plain_word_summaries(agent, Decision::Ask);
    let _ = writeln!(out, "  without asking: {}", allow_words.join("; "));
    let _ = writeln!(out, "  asks first: {}", ask_words.join("; "));
    let _ = writeln!(out, "  own rules that allow more: {}", wider_rules.len());
    if verbose {
        for rule in wider_rules {
            let _ = writeln!(out, "    - {rule}");
        }
    }
}

fn format_delta_counts(
    added_allow: usize,
    removed_allow: usize,
    added_ask: usize,
    removed_ask: usize,
) -> String {
    let mut parts = Vec::new();
    if added_allow > 0 {
        parts.push(format!("+{added_allow} allow"));
    }
    if removed_allow > 0 {
        parts.push(format!("-{removed_allow} allow"));
    }
    if added_ask > 0 {
        parts.push(format!("+{added_ask} ask"));
    }
    if removed_ask > 0 {
        parts.push(format!("-{removed_ask} ask"));
    }
    parts.join(", ")
}

fn format_codex_delta_counts(added: usize, removed: usize) -> String {
    let mut parts = Vec::new();
    if added > 0 {
        parts.push(format!("+{added} rule(s)"));
    }
    if removed > 0 {
        parts.push(format!("-{removed} rule(s)"));
    }
    parts.join(", ")
}

fn json_file_unchanged(p: &JsonPlan) -> bool {
    p.added_allow.is_empty()
        && p.added_ask.is_empty()
        && p.removed_allow.is_empty()
        && p.removed_ask.is_empty()
}

fn json_has_dropped(p: &JsonPlan) -> bool {
    !p.dropped_allow.is_empty() || !p.dropped_ask.is_empty()
}

fn codex_file_unchanged(p: &CodexPlan) -> bool {
    p.added_lines.is_empty() && p.removed_lines.is_empty()
}

fn codex_has_dropped(p: &CodexPlan) -> bool {
    !p.dropped_lines.is_empty()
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
    let mut has_file_changes = false;
    let mut has_record_changes = false;

    // Load manifest once and keep its snapshot so apply verifies it did not
    // change during confirmation. Missing manifest is OK; read/parse/symlink
    // errors fail immediately (including in --check).
    let (mut manifest, mut manifest_snap, manifest_mode) =
        match load_manifest_with_snapshot(env, writable) {
            Ok(loaded) => loaded,
            Err(err) => {
                let _ = writeln!(stderr, "{CLI} setup permission: {err}");
                return 1;
            }
        };

    for agent in selected_agents(options) {
        if !agent_installed(agent, &env.path) {
            items.push(ApplyItem::Skipped {
                agent,
                reason: "not installed",
            });
            continue;
        }
        let path = agent.config_path(env);
        let recorded = find_manifest_entry(&manifest, agent, &path);
        let planned = match agent {
            Agent::Claude => plan_json_apply(
                agent,
                env,
                &claude_allow_rules(),
                &claude_ask_rules(),
                recorded,
                writable,
            )
            .map(|p| {
                let unchanged = json_file_unchanged(&p);
                if unchanged && (is_check || !json_has_dropped(&p)) {
                    ApplyItem::UpToDate {
                        agent,
                        path: p.path,
                        wider_rules: p.wider_rules,
                    }
                } else {
                    ApplyItem::Json(p)
                }
            }),
            Agent::Agy => plan_json_apply(
                agent,
                env,
                &agy_allow_rules(),
                &agy_ask_rules(),
                recorded,
                writable,
            )
            .map(|p| {
                let unchanged = json_file_unchanged(&p);
                if unchanged && (is_check || !json_has_dropped(&p)) {
                    ApplyItem::UpToDate {
                        agent,
                        path: p.path,
                        wider_rules: p.wider_rules,
                    }
                } else {
                    ApplyItem::Json(p)
                }
            }),
            Agent::Codex => plan_codex_apply(env, recorded, writable).map(|p| {
                let unchanged = codex_file_unchanged(&p);
                if unchanged && (is_check || !codex_has_dropped(&p)) {
                    ApplyItem::UpToDate {
                        agent,
                        path: p.path,
                        wider_rules: p.wider_rules,
                    }
                } else {
                    ApplyItem::Codex(p)
                }
            }),
        };
        match planned {
            Ok(item) => {
                match &item {
                    ApplyItem::Json(p) => {
                        if !json_file_unchanged(p) {
                            has_file_changes = true;
                        } else if json_has_dropped(p) {
                            has_record_changes = true;
                        }
                    }
                    ApplyItem::Codex(p) => {
                        if !codex_file_unchanged(p) {
                            has_file_changes = true;
                        } else if codex_has_dropped(p) {
                            has_record_changes = true;
                        }
                    }
                    _ => {}
                }
                items.push(item);
            }
            Err(error) => {
                has_error = true;
                items.push(ApplyItem::Failed { agent, path, error });
            }
        }
    }
    let has_changes = has_file_changes || has_record_changes;

    if !options.json {
        for item in &items {
            match item {
                ApplyItem::Skipped { agent, reason } => {
                    let _ = writeln!(stdout, "{}: skipped ({reason})", agent.as_str());
                }
                ApplyItem::Failed { agent, path, error } => {
                    let _ = writeln!(stderr, "{}: {} ({error})", agent.as_str(), path.display());
                }
                ApplyItem::UpToDate {
                    agent,
                    path,
                    wider_rules,
                } => {
                    let _ = writeln!(
                        stdout,
                        "{}: up to date ({})",
                        agent.as_str(),
                        path.display()
                    );
                    if is_check {
                        print_check_sections(stdout, *agent, wider_rules, options.verbose);
                    }
                }
                ApplyItem::Json(p) => {
                    if json_file_unchanged(p) && json_has_dropped(p) {
                        let dropped = p.dropped_allow.len() + p.dropped_ask.len();
                        let _ = writeln!(
                            stdout,
                            "{}: will clean stale manifest record ({dropped} dropped old entry/entries; file unchanged)",
                            p.agent.as_str()
                        );
                    } else {
                        let verb = if p.existed { "update" } else { "create" };
                        let delta = format_delta_counts(
                            p.added_allow.len(),
                            p.removed_allow.len(),
                            p.added_ask.len(),
                            p.removed_ask.len(),
                        );
                        let old_note = if !p.removed_allow.is_empty() || !p.removed_ask.is_empty() {
                            "; old rules from earlier policy"
                        } else {
                            ""
                        };
                        let _ = writeln!(
                            stdout,
                            "{}: will {verb} {} ({delta}{old_note})",
                            p.agent.as_str(),
                            p.path.display(),
                        );
                    }
                    if is_check {
                        print_check_sections(stdout, p.agent, &p.wider_rules, options.verbose);
                    }
                    if options.verbose {
                        for r in &p.removed_allow {
                            let _ = writeln!(stdout, "    - old allow: {r}");
                        }
                        for r in &p.removed_ask {
                            let _ = writeln!(stdout, "    - old ask: {r}");
                        }
                        for r in &p.added_allow {
                            let _ = writeln!(stdout, "    + allow: {r}");
                        }
                        for r in &p.added_ask {
                            let _ = writeln!(stdout, "    + ask: {r}");
                        }
                    }
                }
                ApplyItem::Codex(p) => {
                    if codex_file_unchanged(p) && codex_has_dropped(p) {
                        let dropped = p.dropped_lines.len();
                        let _ = writeln!(
                            stdout,
                            "codex: will clean stale manifest record ({dropped} dropped old entry/entries; file unchanged)"
                        );
                    } else {
                        let verb = if p.existed { "update" } else { "create" };
                        let delta =
                            format_codex_delta_counts(p.added_lines.len(), p.removed_lines.len());
                        let old_note = if !p.removed_lines.is_empty() {
                            "; old rules from earlier policy"
                        } else {
                            ""
                        };
                        let _ = writeln!(
                            stdout,
                            "codex: will {verb} {} ({delta}{old_note})",
                            p.path.display(),
                        );
                    }
                    if is_check {
                        print_check_sections(stdout, Agent::Codex, &p.wider_rules, options.verbose);
                    }
                    if options.verbose {
                        for r in &p.removed_lines {
                            let _ = writeln!(stdout, "    - old rule: {r}");
                        }
                        for r in &p.added_lines {
                            let _ = writeln!(stdout, "    + rule: {r}");
                        }
                    }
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
        return if has_file_changes || has_error { 1 } else { 0 };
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
    if let Err(err) = verify_snapshot(&manifest_path(env), &manifest_snap) {
        let _ = writeln!(stderr, "{CLI} setup permission: {err}");
        return 1;
    }

    let mut write_error = has_error;
    for item in &items {
        let (
            agent,
            base_dir,
            path,
            existed,
            original_bytes,
            snapshot,
            mode,
            new_bytes,
            file_unchanged,
            fresh,
            rm_allow,
            rm_ask,
            rm_lines,
            dr_allow,
            dr_ask,
            dr_lines,
        ) = match item {
            ApplyItem::Json(p) => (
                p.agent,
                &p.base_dir,
                &p.path,
                p.existed,
                &p.original_bytes,
                &p.snapshot,
                p.mode,
                &p.new_bytes,
                json_file_unchanged(p),
                ManifestEntry {
                    path: p.path.to_string_lossy().into_owned(),
                    base_dir: Some(p.base_dir.to_string_lossy().into_owned()),
                    existed: p.existed,
                    backup_path: None,
                    added_allow: p.added_allow.clone(),
                    added_ask: p.added_ask.clone(),
                    added_lines: Vec::new(),
                    added_header: false,
                    created_permissions_obj: p.created_permissions_obj,
                    created_allow_arr: p.created_allow_arr,
                    created_ask_arr: p.created_ask_arr,
                },
                p.removed_allow.as_slice(),
                p.removed_ask.as_slice(),
                &[][..],
                p.dropped_allow.as_slice(),
                p.dropped_ask.as_slice(),
                &[][..],
            ),
            ApplyItem::Codex(p) => (
                Agent::Codex,
                &p.base_dir,
                &p.path,
                p.existed,
                &p.original_bytes,
                &p.snapshot,
                p.mode,
                &p.new_bytes,
                codex_file_unchanged(p),
                ManifestEntry {
                    path: p.path.to_string_lossy().into_owned(),
                    base_dir: Some(p.base_dir.to_string_lossy().into_owned()),
                    existed: p.existed,
                    backup_path: None,
                    added_allow: Vec::new(),
                    added_ask: Vec::new(),
                    added_lines: p.added_lines.clone(),
                    added_header: p.added_header,
                    created_permissions_obj: false,
                    created_allow_arr: false,
                    created_ask_arr: false,
                },
                &[][..],
                &[][..],
                p.removed_lines.as_slice(),
                &[][..],
                &[][..],
                p.dropped_lines.as_slice(),
            ),
            ApplyItem::Skipped { .. } | ApplyItem::Failed { .. } | ApplyItem::UpToDate { .. } => {
                continue;
            }
        };

        if !file_unchanged {
            if let Err(err) = check_no_symlinks_under(base_dir, path)
                .and_then(|()| verify_snapshot(path, snapshot))
            {
                let _ = writeln!(stderr, "{}: {err}", agent.as_str());
                write_error = true;
                continue;
            }
        }

        let backup_path = match original_bytes {
            Some(orig) if existed && !file_unchanged => {
                match write_backup(path, orig, env.now_secs) {
                    Ok(bp) => Some(bp.to_string_lossy().into_owned()),
                    Err(err) => {
                        let _ = writeln!(stderr, "{}: {err}", agent.as_str());
                        write_error = true;
                        continue;
                    }
                }
            }
            _ => None,
        };

        // Write-ahead: save the manifest entry BEFORE changing the settings file.
        let mut entry = fresh;
        entry.backup_path = backup_path;
        let key = manifest_entry_key(&manifest, agent, path);
        let prev = manifest.entries.get(&key).cloned();
        let prev_version = manifest.version;
        manifest.version = Some(POLICY_VERSION);
        manifest.entries.insert(
            key.clone(),
            merge_manifest_entry(
                prev.as_ref(),
                entry,
                ManifestRemovals {
                    allow: rm_allow,
                    ask: rm_ask,
                    lines: rm_lines,
                    dropped_allow: dr_allow,
                    dropped_ask: dr_ask,
                    dropped_lines: dr_lines,
                },
            ),
        );
        if let Err(err) = save_manifest_checked(env, &manifest, &mut manifest_snap, manifest_mode) {
            manifest.version = prev_version;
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

        if file_unchanged {
            // Record-only cleanup: settings file already matches the new policy.
            continue;
        }

        // Re-verify right before atomic rename so content, identity, and mode still match.
        if let Err(err) = check_no_symlinks_under(base_dir, path)
            .and_then(|()| verify_snapshot(path, snapshot))
            .and_then(|()| write_atomic(path, new_bytes, mode).map(|_| ()))
        {
            // Settings file was not changed; restore previous manifest entry so we
            // do not claim rules that were never added.
            manifest.version = prev_version;
            match prev {
                Some(old) => {
                    manifest.entries.insert(key, old);
                }
                None => {
                    manifest.entries.remove(&key);
                }
            }
            if let Err(merr) =
                save_manifest_checked(env, &manifest, &mut manifest_snap, manifest_mode)
            {
                let _ = writeln!(stderr, "{CLI} setup permission: {merr}");
            }
            let _ = writeln!(stderr, "{}: {err}", agent.as_str());
            write_error = true;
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
            ApplyItem::UpToDate {
                agent,
                path,
                wider_rules,
            } => json!({
                "agent": agent.as_str(),
                "path": path.to_string_lossy(),
                "status": "up_to_date",
                "allowed_summary": plain_word_summaries(*agent, Decision::Allow),
                "ask_summary": plain_word_summaries(*agent, Decision::Ask),
                "wider_count": wider_rules.len(),
                "wider_rules": wider_rules,
            }),
            ApplyItem::Json(p) => json!({
                "agent": p.agent.as_str(),
                "path": p.path.to_string_lossy(),
                "status": if p.existed { "update" } else { "create" },
                "added_allow": p.added_allow,
                "added_ask": p.added_ask,
                "removed_allow": p.removed_allow,
                "removed_ask": p.removed_ask,
                "allowed_summary": plain_word_summaries(p.agent, Decision::Allow),
                "ask_summary": plain_word_summaries(p.agent, Decision::Ask),
                "wider_count": p.wider_rules.len(),
                "wider_rules": p.wider_rules,
            }),
            ApplyItem::Codex(p) => json!({
                "agent": "codex",
                "path": p.path.to_string_lossy(),
                "status": if p.existed { "update" } else { "create" },
                "added_rules": p.added_lines,
                "removed_rules": p.removed_lines,
                "allowed_summary": plain_word_summaries(Agent::Codex, Decision::Allow),
                "ask_summary": plain_word_summaries(Agent::Codex, Decision::Ask),
                "wider_count": p.wider_rules.len(),
                "wider_rules": p.wider_rules,
            }),
        })
        .collect();
    json!({
        "mode": mode,
        "policy_version": POLICY_VERSION,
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
    let writable = !options.dry_run;
    let (mut manifest, mut manifest_snap, manifest_mode) =
        match load_manifest_with_snapshot(env, writable) {
            Ok(loaded) => loaded,
            Err(err) => {
                let _ = writeln!(stderr, "{CLI} setup permission --undo: {err}");
                return 1;
            }
        };

    let mut items = Vec::new();
    let mut has_error = false;
    let mut has_changes = false;

    for agent in selected_agents(options) {
        let keys = manifest_keys_for_agent(&manifest, agent);
        if keys.is_empty() {
            items.push(UndoItem::Skipped {
                agent,
                reason: "nothing recorded to undo",
            });
            continue;
        }
        for key in keys {
            let entry = &manifest.entries[&key];
            let path = PathBuf::from(&entry.path);
            let base_dir = entry
                .base_dir
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| agent.base_dir(env));
            if let Err(error) = check_no_symlinks_under(&base_dir, &path) {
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
                            mode: 0o600,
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
                    // Stale manifest entry for a missing file: clear it on undo.
                    has_changes = true;
                    items.push(UndoItem::Planned {
                        agent,
                        key,
                        base_dir,
                        path,
                        mode: 0o600,
                        snapshot: missing_snapshot(),
                        backup_path: entry.backup_path.clone(),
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

            let action = match agent {
                Agent::Claude | Agent::Agy => plan_json_undo(entry, &bytes),
                Agent::Codex => plan_codex_undo(entry, &bytes),
            };

            match action {
                Ok(act) => {
                    // Even a Noop entry is cleared from the manifest so stale entries
                    // do not claim rules the user adds later.
                    has_changes = true;
                    items.push(UndoItem::Planned {
                        agent,
                        key,
                        base_dir,
                        path,
                        mode,
                        snapshot,
                        backup_path: entry.backup_path.clone(),
                        action: act,
                    });
                }
                Err(error) => {
                    has_error = true;
                    items.push(UndoItem::Failed { agent, path, error });
                }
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
                    backup_path,
                    action,
                    ..
                } => {
                    match action {
                        UndoAction::RemoveFile => {
                            let _ = writeln!(
                                stdout,
                                "{}: will remove {}",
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
                    }
                    if let Some(backup) = backup_path {
                        let _ = writeln!(stdout, "  backup kept at {backup}");
                    }
                }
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
    if let Err(err) = verify_snapshot(&manifest_path(env), &manifest_snap) {
        let _ = writeln!(stderr, "{CLI} setup permission --undo: {err}");
        return 1;
    }

    let mut write_error = has_error;
    for item in &items {
        let UndoItem::Planned {
            agent,
            key,
            base_dir,
            path,
            mode,
            snapshot,
            action,
            ..
        } = item
        else {
            continue;
        };
        if !matches!(action, UndoAction::Noop) {
            if let Err(err) = check_no_symlinks_under(base_dir, path)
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
            UndoAction::Rewrite { bytes, .. } => write_atomic(path, bytes, *mode).map(|_| ()),
            UndoAction::Noop => Ok(()),
        };
        if let Err(err) = res {
            let _ = writeln!(stderr, "{}: {err}", agent.as_str());
            write_error = true;
            continue;
        }
        manifest.entries.remove(key);
        if let Err(err) = save_manifest_checked(env, &manifest, &mut manifest_snap, manifest_mode) {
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
                backup_path,
                action,
                ..
            } => {
                let status = match action {
                    UndoAction::RemoveFile => "remove",
                    UndoAction::Rewrite { .. } => "remove_added",
                    UndoAction::Noop => "noop",
                };
                json!({
                    "agent": agent.as_str(),
                    "path": path.to_string_lossy(),
                    "status": status,
                    "backup_kept": backup_path,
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
    let raw_codex = std::env::var_os("CODEX_HOME");
    let codex_home = match raw_codex.as_deref().filter(|v| !v.is_empty()) {
        Some(raw) if Path::new(raw).is_relative() => {
            let Ok(cwd) = std::env::current_dir() else {
                let _ = writeln!(
                    stderr,
                    "Nothing was changed: CODEX_HOME is relative and current directory is unavailable."
                );
                return 1;
            };
            resolve_codex_home(Some(raw), &home, &cwd)
        }
        other => resolve_codex_home(other, &home, Path::new("")),
    };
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
        // #578: git is narrowed to reading commands + add/commit/fetch/push.
        assert!(!allow.contains(&"Bash(git *)".to_owned()));
        assert!(allow.contains(&"Bash(git diff *)".to_owned()));
        assert!(ask.contains(&"Bash(git tag)".to_owned()));
        assert!(ask.contains(&"Bash(git push * --force)".to_owned()));
        assert!(ask.contains(&"Bash(git push * --force *)".to_owned()));
        assert!(ask.contains(&"Bash(git push * --delete)".to_owned()));
        assert!(ask.contains(&"Bash(rusterm tab open * --cmd=*)".to_owned()));
    }

    #[test]
    fn codex_rules_format_is_valid_prefix_rule_lines() {
        let text = codex_rules_text();
        assert!(text.starts_with(CODEX_HEADER));
        // #578: Codex allows only safe rusterm and read-only gh commands (no cargo allow).
        assert!(!text.contains("prefix_rule(pattern = [\"cargo\"], decision = \"allow\")"));
        assert!(text
            .contains("prefix_rule(pattern = [\"gh\", \"pr\", \"view\"], decision = \"allow\")"));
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

    #[test]
    fn preview_channel_uses_its_own_files_and_keeps_cli_rule() {
        let env = Env {
            home: PathBuf::from("/tmp/example-home"),
            codex_home: PathBuf::from("/tmp/example-home/.codex"),
            path: OsString::new(),
            caller: Caller::default(),
            channel: crate::names::CLI_PREVIEW.to_owned(),
            now_secs: 1,
        };
        assert_eq!(
            Agent::Codex.config_path(&env),
            PathBuf::from(format!(
                "/tmp/example-home/.codex/rules/{}.rules",
                crate::names::CLI_PREVIEW
            ))
        );
        assert_eq!(
            manifest_path(&env),
            PathBuf::from(format!(
                "/tmp/example-home/.{}/setup-permission.json",
                crate::names::CLI_PREVIEW
            ))
        );
        assert!(policy_rules().iter().any(|r| r.tokens[0] == CLI));
    }
}
