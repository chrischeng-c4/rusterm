//! `rusterm wt new` (#203): a new worktree on a new branch, a tab in it and an
//! agent in the tab. See `docs/new-work.md`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::caller::{Failed, Outcome, Patience};
use crate::cli::{request as ask, AGENT_BRIEF};
use crate::discover::{self, WorktreeLayout};
use crate::git_run::{self, Limit};
use crate::names::{var, CLI};
use crate::start_claude;

macro_rules! group {
    () => {
        "wt"
    };
}
macro_rules! verb {
    () => {
        "new"
    };
}
/// The words of the command. The only place that names it.
pub const GROUP: &str = group!();
pub const VERB: &str = verb!();
/// The second word of the line that is typed into the new tab.
pub const EXEC: &str = "exec";
/// The MCP tool that does the same.
pub const TOOL: &str = "rusterm_new_worktree";
const CLAUDE: &str = "claude";
/// Antigravity CLI (#413).
const AGY: &str = "agy";
/// Codex CLI (#440).
const CODEX: &str = "codex";
/// The agents that can be started.
pub const AGENTS: [&str; 3] = [CLAUDE, AGY, CODEX];
/// The most bytes of the first task.
pub const PROMPT_LIMIT: usize = 256 * 1024;

/// Shared launch specification for the supported interactive agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Agent {
    Claude,
    Agy,
    Codex,
}

impl Agent {
    fn parse(name: &str) -> Option<Self> {
        match name {
            CLAUDE => Some(Self::Claude),
            AGY => Some(Self::Agy),
            CODEX => Some(Self::Codex),
            _ => None,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Claude => CLAUDE,
            Self::Agy => AGY,
            Self::Codex => CODEX,
        }
    }

    const fn passes_session_name(self) -> bool {
        matches!(self, Self::Claude)
    }

    const fn refuses_single_word_prompt(self) -> bool {
        matches!(self, Self::Claude)
    }

    const fn reports_wait_and_failure(self) -> bool {
        matches!(self, Self::Agy | Self::Codex)
    }

    fn build_args(
        self,
        session_name: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt: Option<String>,
        read_only: bool,
    ) -> Vec<String> {
        let mut args = match self {
            Self::Claude => session_name
                .map(|name| vec![format!("--name={name}")])
                .unwrap_or_default(),
            Self::Agy => vec!["--no-server".to_owned()],
            Self::Codex => vec!["--no-daemon".to_owned()],
        };
        if read_only {
            if let Some(kind) = crate::agent_catalog::AgentKind::parse(self.name()) {
                for flag in crate::roles::read_only_flags(kind) {
                    args.push((*flag).to_owned());
                }
            }
        }
        if let Some(model) = model {
            args.push(format!("--model={model}"));
        }
        if let Some(effort) = effort {
            match self {
                Self::Claude | Self::Agy => args.push(format!("--effort={effort}")),
                Self::Codex => {
                    args.push("-c".to_owned());
                    args.push(format!("model_reasoning_effort={effort}"));
                }
            }
        }
        if let Some(prompt) = prompt {
            match self {
                Self::Agy => args.push(format!("--prompt-interactive={prompt}")),
                Self::Claude | Self::Codex => args.extend(["--".to_owned(), prompt]),
            }
        }
        args
    }
}

/// The usage line of the command, derived from [`crate::roles::names_pipe`].
pub(crate) fn usage() -> String {
    format!(
        "{CLI} {GROUP} {VERB} <name> [--ws <ws>] [--branch <br>] [--base <ref>]\n              [--role {}] [--writable]\n              [--agent claude|agy|codex] [--model <model>] [--effort <level>]\n              [--session-name <name>]\n              [--prompt <text> | --prompt-file <file>] [--bg] [--json]",
        crate::roles::names_pipe()
    )
}
pub(crate) use {group, verb};

/// What the caller asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub name: String,
    pub workspace: Option<String>,
    pub workspace_from_env: bool,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub role: Option<String>,
    /// Explicit user opt-in allowing write access for `--role reviewer` when
    /// the agent has no reliable read-only mode (#515).
    pub writable: bool,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session_name: Option<String>,
    pub prompt: Option<String>,
    pub prompt_file: Option<PathBuf>,
    pub background: bool,
}

/// Where the command runs, and how long it waits.
#[derive(Clone, Debug)]
pub struct Env {
    pub socket: PathBuf,
    pub cwd: PathBuf,
    /// The program that the tab runs to start the agent.
    pub exe: PathBuf,
    /// Where the private folder of the arguments is made.
    pub temp: PathBuf,
    /// Set for every git that is run.
    pub git_env: Vec<(OsString, OsString)>,
    pub fetch_limit: Duration,
    pub launch_limit: Duration,
    /// How long an agent that the app does not report must stay alive.
    pub settle: Duration,
    /// Model/effort catalog lookup environment (PATH, cache path, timeout).
    pub catalog: crate::agent_catalog::Env,
}

impl Env {
    /// That of this process.
    pub fn current() -> Result<Self, String> {
        Ok(Self {
            socket: crate::cli::socket_path(),
            cwd: std::env::current_dir().map_err(|e| format!("no current folder: {e}"))?,
            exe: std::env::current_exe()
                .and_then(fs::canonicalize)
                .map_err(|e| format!("cannot find the program of {CLI}: {e}"))?,
            temp: std::env::temp_dir(),
            git_env: Vec::new(),
            fetch_limit: Duration::from_secs(60),
            launch_limit: Duration::from_secs(60),
            settle: Duration::from_secs(5),
            catalog: crate::agent_catalog::Env::current(),
        })
    }
}

/// What was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub repository: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base: String,
    pub base_commit: String,
    pub workspace: String,
    pub session_id: u64,
    pub session_name: String,
    pub agent: String,
    /// Resolved role when launched with `--role`.
    pub role: Option<crate::roles::AgentRole>,
    /// Resolved write-mode flag (`Some(true)` for read-only reviewer,
    /// `Some(false)` for writable reviewer opt-in or planner, `None` otherwise).
    pub read_only: Option<bool>,
    /// The agent stands at a question of its own, for example whether to
    /// trust the folder. Only `agy` says so.
    pub waits: bool,
    /// Non-fatal validation warnings (stale/offline catalog, unverified model/effort).
    pub warnings: Vec<String>,
}

impl Started {
    pub fn text(&self) -> String {
        let short = self.base_commit.get(..7).unwrap_or(&self.base_commit);
        let mut text = format!(
            "Started {} in a new worktree.\n  repository  {}\n  worktree    {}\n  branch      {}\n  base        {} ({short})\n  tab         #{} in '{}'\n",
            self.agent,
            self.repository.display(),
            self.worktree.display(),
            self.branch,
            self.base,
            self.session_id,
            self.workspace,
        );
        if !self.session_name.is_empty() {
            text.push_str(&format!("  session     {}\n", self.session_name));
        }
        if let Some(role) = self.role {
            match crate::roles::read_only_note_for(role, self.read_only) {
                Some(note) => text.push_str(&format!("  role        {} ({note})\n", role.as_str())),
                None => text.push_str(&format!("  role        {}\n", role.as_str())),
            }
        }
        if self.waits {
            text.push_str(&format!(
                "The tab waits for you: {} asks something before it goes on.\n",
                self.agent
            ));
        }
        text
    }

    pub fn json(&self) -> Value {
        let mut made = json!({
            "repository": self.repository,
            "worktree": self.worktree,
            "branch": self.branch,
            "base": self.base,
            "base_commit": self.base_commit,
            "workspace": self.workspace,
            "session_id": self.session_id,
            "agent": self.agent,
        });
        if !self.session_name.is_empty() {
            made["session_name"] = json!(self.session_name);
        }
        if let Some(role) = self.role {
            made["role"] = json!(role.as_str());
            if let Some(ro) = self.read_only {
                made["read_only"] = json!(ro);
            }
        }
        if self.waits {
            made["waits_for_user"] = json!(true);
        }
        if !self.warnings.is_empty() {
            made["warnings"] = json!(self.warnings);
        }
        made
    }
}

/// The request with everything checked that needs neither git nor the app.
struct Checked {
    agent: Agent,
    model: Option<String>,
    effort: Option<String>,
    role: Option<crate::roles::AgentRole>,
    read_only: Option<bool>,
    pinned_profile_id: Option<String>,
    branch: String,
    prompt: Option<String>,
    warnings: Vec<String>,
}

struct LaunchSelection {
    agent: Agent,
    model: Option<String>,
    effort: Option<String>,
    role: Option<crate::roles::AgentRole>,
    pinned_profile_id: Option<String>,
    profile_auth_source: Option<String>,
}

/// Validates offline request constraints (no RPC, no `git`) before querying
/// `profile.current` so bad flags or missing folders fail immediately.
fn check_offline_agent_inputs(
    role_name: Option<&str>,
    flag_agent: Option<&str>,
    flag_model: Option<&str>,
    flag_effort: Option<&str>,
    session_name: Option<&str>,
    prompt: Option<&str>,
    prompt_file: Option<&Path>,
) -> Result<Option<String>, String> {
    if let Some(raw_role) = role_name {
        crate::roles::AgentRole::parse(raw_role)
            .ok_or_else(|| crate::roles::unknown_role_error(raw_role))?;
    }
    let known_agent =
        match flag_agent {
            Some(name) => Some(Agent::parse(name).ok_or_else(|| {
                format!("unknown agent {name:?}. Supported: {}.", AGENTS.join(", "))
            })?),
            None if role_name.is_none() => Some(Agent::parse(AGENTS[0]).ok_or_else(|| {
                format!(
                    "unknown agent {:?}. Supported: {}.",
                    AGENTS[0],
                    AGENTS.join(", ")
                )
            })?),
            None => None,
        };
    if let Some(agent) = known_agent {
        crate::agent_catalog::check_syntax(agent.name(), flag_model, flag_effort)?;
    } else {
        if let Some(model) = flag_model {
            crate::agent_catalog::check_model_syntax(model)?;
        }
        if let Some(effort) = flag_effort {
            crate::agent_catalog::check_effort_syntax_any(effort)?;
        }
    }
    if let Some(name) = session_name {
        crate::pane_name::checked(name)?;
    }
    let prompt = match (prompt, prompt_file) {
        (Some(_), Some(_)) => return Err("give --prompt or --prompt-file, not both.".into()),
        (Some(text), None) => Some(text.to_owned()),
        (None, Some(file)) => Some(read_prompt(file)?),
        (None, None) => None,
    };
    if let Some(prompt) = &prompt {
        match known_agent {
            Some(agent) => check_prompt(agent, prompt)?,
            None => check_prompt_common(prompt)?,
        }
    }
    Ok(prompt)
}

/// Resolves `--role` against `profile.current` when requested, else keeps the
/// exact pre-existing `(agent, model, effort)` selection with zero extra RPCs.
fn resolve_selection(
    role_name: Option<&str>,
    flag_agent: Option<&str>,
    flag_model: Option<&str>,
    flag_effort: Option<&str>,
    env: &Env,
    patience: &mut Patience,
) -> Result<LaunchSelection, Failed> {
    let Some(raw_role) = role_name else {
        let name = flag_agent.unwrap_or(AGENTS[0]);
        let agent = Agent::parse(name)
            .ok_or_else(|| format!("unknown agent {name:?}. Supported: {}.", AGENTS.join(", ")))?;
        return Ok(LaunchSelection {
            agent,
            model: flag_model.map(str::to_owned),
            effort: flag_effort.map(str::to_owned),
            role: None,
            pinned_profile_id: None,
            profile_auth_source: None,
        });
    };
    let role = crate::roles::AgentRole::parse(raw_role)
        .ok_or_else(|| crate::roles::unknown_role_error(raw_role))?;
    let profile = ask(&env.socket, "profile.current", json!({}), patience)?;
    let pinned_profile_id = profile
        .get("profile_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let profile_auth_source = profile
        .get("auth_source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let flags = crate::roles::RoleFlags {
        agent: flag_agent.map(str::to_owned),
        model: flag_model.map(str::to_owned),
        effort: flag_effort.map(str::to_owned),
    };
    let resolved = crate::roles::resolve_from_profile_json(role, &profile, &flags)?;
    let agent = Agent::parse(&resolved.agent).ok_or_else(|| {
        format!(
            "unknown agent {:?} for role '{}'. Supported: {}.",
            resolved.agent,
            role.as_str(),
            AGENTS.join(", ")
        )
    })?;
    Ok(LaunchSelection {
        agent,
        model: resolved.model,
        effort: resolved.effort,
        role: Some(role),
        pinned_profile_id,
        profile_auth_source,
    })
}

/// Checks catalog validation, prompt, and (when `--role` is set) executable
/// availability before any `git` work or `tab.open` RPC.
fn check_agent_options(
    selection: &LaunchSelection,
    explicit_auth_source: Option<&str>,
    writable: bool,
    prompt: Option<&str>,
    catalog_env: &crate::agent_catalog::Env,
    project_root: Option<&Path>,
) -> Result<(Vec<String>, Option<bool>), String> {
    let agent = selection.agent;
    let read_only = match selection.role {
        Some(role) => crate::roles::read_only_for_agent(role, agent.name(), writable)?,
        None => {
            if writable {
                return Err("--writable can only be used with --role reviewer.".into());
            }
            None
        }
    };
    if read_only == Some(true) && agent == Agent::Codex {
        let codex_home = codex_home_for_check(&catalog_env.extra_env);
        let project_dirs = project_root
            .map(crate::roles::codex_project_dirs)
            .unwrap_or_default();
        if let Some(reason) = crate::roles::codex_rules_refusal_in(
            codex_home.as_deref(),
            &project_dirs,
            Some(Path::new(crate::roles::CODEX_SYSTEM_RULES_DIR)),
        ) {
            return Err(reason);
        }
    }
    let validation = crate::agent_catalog::validate(
        agent.name(),
        selection.model.as_deref(),
        selection.effort.as_deref(),
        catalog_env,
    )?;
    if selection.role.is_some() {
        let auth_source = explicit_auth_source
            .or(selection.profile_auth_source.as_deref())
            .or(catalog_env.auth_source.as_deref());
        let Some(program) = crate::agent_catalog::lookup_program(
            agent.name(),
            catalog_env.path.as_deref(),
            auth_source,
            catalog_env.claude_program.as_deref(),
        ) else {
            return Err(format!(
                "{} is not installed (not found in PATH).",
                agent.name()
            ));
        };
        let version_program =
            if agent == Agent::Claude && auth_source.is_some_and(|s| s != "native") {
                let real = crate::auth::binary()?;
                if !crate::agent_catalog::is_executable(&real) {
                    return Err(format!("{} is not executable.", real.display()));
                }
                real
            } else {
                program
            };
        if read_only == Some(true) {
            let Some(kind) = crate::agent_catalog::AgentKind::parse(agent.name()) else {
                return Err(format!(
                    "--role reviewer with {} is refused: unknown agent.",
                    agent.name()
                ));
            };
            let output = probe_program_version(&version_program, catalog_env)?;
            crate::roles::check_read_only_version(kind, &output)?;
        }
    }
    if let Some(prompt) = prompt {
        check_prompt(agent, prompt)?;
    }
    let mut warnings = validation.warnings;
    if selection.role.is_some() {
        if let Some(warn) =
            crate::roles::persistent_warning(agent.name(), selection.effort.as_deref())
        {
            warnings.push(warn);
        }
    }
    Ok((warnings, read_only))
}

fn probe_program_version(
    program: &Path,
    catalog_env: &crate::agent_catalog::Env,
) -> Result<String, String> {
    crate::roles::probe_program_version(
        program,
        catalog_env.path.as_deref(),
        &catalog_env.extra_env,
    )
}

fn codex_home_for_check(extra_env: &[(OsString, OsString)]) -> Option<PathBuf> {
    let lookup = |key: &str| {
        extra_env
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var_os(key))
            .filter(|v| !v.is_empty())
    };
    lookup("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| lookup("HOME").map(|h| PathBuf::from(h).join(".codex")))
}

fn check(
    request: &Request,
    selection: LaunchSelection,
    prompt: Option<String>,
    catalog_env: &crate::agent_catalog::Env,
) -> Result<Checked, String> {
    let branch = request.branch.as_deref().unwrap_or(&request.name);
    let refused = || format!("{branch:?} is not a valid branch name.");
    let project_root = std::env::current_dir().ok();
    let (warnings, read_only) = check_agent_options(
        &selection,
        None,
        request.writable,
        prompt.as_deref(),
        catalog_env,
        project_root.as_deref(),
    )?;
    let valid = Command::new("git")
        .args(["check-ref-format", &format!("refs/heads/{branch}")])
        .status()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !valid.success() {
        return Err(refused());
    }
    Ok(Checked {
        agent: selection.agent,
        model: selection.model,
        effort: selection.effort,
        role: selection.role,
        read_only,
        pinned_profile_id: selection.pinned_profile_id,
        branch: branch.to_owned(),
        prompt,
        warnings,
    })
}

fn read_prompt(file: &Path) -> Result<String, String> {
    let failed = |why: String| format!("cannot read the task from {}: {why}", file.display());
    let meta = fs::metadata(file).map_err(|e| failed(e.to_string()))?;
    if !meta.is_file() {
        return Err(failed("not a file".into()));
    }
    let mut text = Vec::new();
    fs::File::open(file)
        .and_then(|f| f.take(PROMPT_LIMIT as u64 + 1).read_to_end(&mut text))
        .map_err(|e| failed(e.to_string()))?;
    if text.len() > PROMPT_LIMIT {
        return Err(too_long());
    }
    String::from_utf8(text).map_err(|_| failed("not UTF-8 text".into()))
}

fn too_long() -> String {
    format!("the task is longer than {} KiB.", PROMPT_LIMIT / 1024)
}

fn check_prompt_common(prompt: &str) -> Result<(), String> {
    if prompt.trim().is_empty() {
        return Err("the task is empty.".into());
    }
    if prompt.contains('\0') {
        return Err("the task holds a NUL byte.".into());
    }
    if prompt.len() > PROMPT_LIMIT {
        return Err(too_long());
    }
    Ok(())
}

fn check_prompt(agent: Agent, prompt: &str) -> Result<(), String> {
    check_prompt_common(prompt)?;
    // `claude -- mcp` still runs its command `mcp`. `agy` gets the task as the
    // value of a flag, and `codex` separates options with `--`.
    if agent.refuses_single_word_prompt()
        && prompt.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        return Err(format!(
            "the task is the one word {prompt:?}, which claude would read as a command. Write a sentence."
        ));
    }
    Ok(())
}

/// What the app says of the workspace that was asked for.
struct Workspace {
    /// What names it to the app.
    selector: Value,
    name: String,
    folder: PathBuf,
    layout: WorktreeLayout,
}

fn workspace(listed: &Value, asked: Option<&str>) -> Result<Workspace, String> {
    let all = listed["workspaces"].as_array().cloned().unwrap_or_default();
    let found = match asked {
        None => all.iter().position(|w| w["selected"] == true),
        Some(asked) => all
            .iter()
            .position(|w| w["name"] == asked)
            .or_else(|| {
                let key = crate::unique_names::compare_key(asked);
                let hits: Vec<usize> = all
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| {
                        w["name"]
                            .as_str()
                            .is_some_and(|n| crate::unique_names::compare_key(n) == key)
                    })
                    .map(|(i, _)| i)
                    .collect();
                (hits.len() == 1).then(|| hits[0])
            })
            .or_else(|| asked.parse().ok().filter(|index| *index < all.len())),
    };
    let entry = found.map(|i| &all[i]).ok_or_else(|| match asked {
        Some(asked) => format!("workspace not found: {asked:?}"),
        None => "no workspace available".into(),
    })?;
    let name = entry["name"].as_str().unwrap_or_default().to_owned();
    let same = all.iter().filter(|w| w["name"] == entry["name"]).count();
    let folder = entry["folder"]
        .as_str()
        .ok_or_else(|| format!("workspace {name:?} has no folder"))?;
    Ok(Workspace {
        selector: if same == 1 {
            json!(name)
        } else {
            entry["index"].clone()
        },
        folder: fs::canonicalize(folder)
            .map_err(|e| format!("folder {folder} is not accessible: {e}"))?,
        layout: entry["worktree_layout"]
            .as_str()
            .map_or(Ok(WorktreeLayout::default()), WorktreeLayout::parse)?,
        name,
    })
}

/// The main checkout of the repository to use (`docs/new-work.md`, "Which
/// repository").
fn repository(cwd: &Path, workspace: &Workspace, name: &str) -> Result<PathBuf, String> {
    let main_of = |dir: &Path| {
        discover::worktree_target(dir, name, workspace.layout)
            .ok()
            .map(|(main, _)| main)
    };
    // Real paths, compared part by part.
    if let (Ok(cwd), folder) = (fs::canonicalize(cwd), &workspace.folder) {
        if let Some(main) = main_of(&cwd) {
            let inside_a_checkout = discover::discover_workspace(&main)
                .worktrees
                .iter()
                .any(|checkout| folder.starts_with(&checkout.path));
            if main.starts_with(folder) || inside_a_checkout {
                return Ok(main);
            }
        }
    }
    main_of(&workspace.folder).ok_or_else(|| {
        format!(
            "no git repository: the workspace folder {} is not in one, and the current folder has none of this workspace.",
            workspace.folder.display()
        )
    })
}

/// Runs git in `dir` and returns what it printed. Nothing is ever asked for.
fn git(env: &Env, dir: &Path, args: &[&OsStr], limit: Option<Limit>) -> Result<String, String> {
    git_run::git(&env.git_env, dir, args, limit)
}

fn words<'a>(words: &[&'a str]) -> Vec<&'a OsStr> {
    words.iter().map(|w| OsStr::new(*w)).collect()
}

fn commit_of(env: &Env, repo: &Path, name: &str) -> Result<String, String> {
    let wanted = format!("{name}^{{commit}}");
    git(
        env,
        repo,
        &words(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &wanted,
        ]),
        None,
    )
    .map_err(|_| format!("there is no commit {name:?}."))
}

/// What the branch starts at, by name and commit. Fetches `main` when no base
/// is given.
fn base(env: &Env, repo: &Path, asked: Option<&str>) -> Result<(String, String), String> {
    if let Some(asked) = asked {
        return Ok((asked.to_owned(), commit_of(env, repo, asked)?));
    }
    let remotes = git(env, repo, &words(&["remote"]), None)?;
    if remotes.is_empty() {
        return Ok(("main".into(), commit_of(env, repo, "refs/heads/main")?));
    }
    if !remotes.lines().any(|remote| remote == "origin") {
        return Err("there is no remote called origin. Name the start with --base <ref>.".into());
    }
    let fetch = words(&[
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        "origin",
        "+refs/heads/main:refs/remotes/origin/main",
    ]);
    git(env, repo, &fetch, Some(Limit::of(env.fetch_limit)))
        .map_err(|why| format!("git fetch of main from origin failed: {why}"))?;
    let commit = commit_of(env, repo, "refs/remotes/origin/main")?;
    Ok(("origin/main".into(), commit))
}

fn has_branch(env: &Env, repo: &Path, branch: &str) -> bool {
    let full = format!("refs/heads/{branch}");
    git(
        env,
        repo,
        &words(&["show-ref", "--verify", "--quiet", &full]),
        None,
    )
    .is_ok()
}

/// Makes the worktree and its branch, both new.
fn add_worktree(
    env: &Env,
    repo: &Path,
    target: &Path,
    branch: &str,
    commit: &str,
) -> Result<(), String> {
    let common = discover::common_git_dir(repo).ok_or("the repository has no git folder")?;
    let _making = git_run::one_worktree_at_a_time(&common, Limit::of(env.fetch_limit))?;
    let parent = target.parent().ok_or("the worktree has no parent folder")?;
    let made_parent = !parent.exists();
    fs::create_dir_all(parent).map_err(|e| format!("cannot make {}: {e}", parent.display()))?;
    // Claimed here: git would take an empty folder of somebody else.
    fs::create_dir(target).map_err(|e| format!("cannot make {}: {e}", target.display()))?;
    let mut args = words(&["worktree", "add", "--no-track", "-b", branch, "--"]);
    args.push(target.as_os_str());
    args.push(OsStr::new(commit));
    git(env, repo, &args, None).map(drop).map_err(|why| {
        // Only what is empty goes.
        let folder_stays = fs::remove_dir(target).is_err() && target.exists();
        if made_parent {
            let _ = fs::remove_dir(parent);
        }
        let mut error = format!("git worktree add failed: {why}");
        if folder_stays {
            error.push_str(&format!("\nLeft in place: {}.", target.display()));
        }
        if has_branch(env, repo, branch) {
            error.push_str(&format!("\nLeft in place: branch {branch}."));
        }
        error
    })
}

/// The name for the new session: that asked for, else `<workspace>:<name>`,
/// with a number when an open tab has it.
fn session_name(listed: &Value, workspace: &str, request: &Request) -> String {
    let others: Vec<&str> = listed["tabs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tab| tab["session_name"].as_str())
        .collect();
    let wanted = request
        .session_name
        .clone()
        .unwrap_or_else(|| format!("{workspace}:{}", request.name));
    let name = start_claude::propose(Some(&wanted), None, workspace, "", None, &others).name;
    name.trim().to_owned()
}

/// `text` as one word of a shell line.
fn quoted(text: &Path) -> Result<String, String> {
    let text = text
        .to_str()
        .filter(|t| !t.contains(char::is_control))
        .ok_or_else(|| format!("cannot type the path {}", text.display()))?;
    Ok(format!("'{}'", text.replace('\'', r"'\''")))
}

/// The private folder that hands the arguments to the tab. Removed with it, so
/// a line that the shell reads late starts nothing.
struct Launch(PathBuf);

const ARGUMENTS: &str = "launch.json";
const STATUS: &str = "status";
/// Which of [`AGENTS`] the arguments are for.
const AGENT: &str = "agent";
/// Optional read-only sandbox metadata for `wt exec` (#515).
const READ_ONLY: &str = "read_only";

impl Launch {
    fn new(
        temp: &Path,
        agent: Agent,
        args: &[String],
        read_only_meta: Option<&Value>,
    ) -> Result<Self, String> {
        let dir = temp.join(format!("{CLI}-wt-{}", crate::tab_id::new()));
        let failed = |e: std::io::Error| format!("cannot write {}: {e}", dir.display());
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(failed)?;
        let launch = Self(dir.clone());
        // Write `agent` (and optional `read_only`) before `launch.json`, and
        // remove `launch.json` first in `Drop`, so `wt exec` can never race with
        // timeout cleanup and fall back to a writable `claude`.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(AGENT))
            .and_then(|mut file| file.write_all(agent.name().as_bytes()))
            .map_err(failed)?;
        if let Some(meta) = read_only_meta {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(READ_ONLY))
                .and_then(|mut file| file.write_all(meta.to_string().as_bytes()))
                .map_err(failed)?;
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(ARGUMENTS))
            .and_then(|mut file| file.write_all(json!(args).to_string().as_bytes()))
            .map_err(failed)?;
        Ok(launch)
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join(ARGUMENTS));
        let _ = fs::remove_file(self.0.join(READ_ONLY));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only asks whether the process is there.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Returns when the agent runs in the tab, and whether it waits for the user.
///
/// `agy` says `waiting` at its start also when it is signed in, and `codex` can
/// show a folder trust prompt after a couple of seconds. So their first report
/// says little: the wait ends when they work, and else after three times
/// `settle`.
fn wait_for_agent(
    env: &Env,
    launch: &Launch,
    session: u64,
    agent: Agent,
    pinned_profile_id: Option<&str>,
) -> Result<bool, String> {
    let name = agent.name();
    let deadline = Instant::now() + env.launch_limit;
    let mut started: Option<(libc::pid_t, Instant)> = None;
    let mut waits = false;
    loop {
        if let Ok(status) = fs::read_to_string(launch.0.join(STATUS)) {
            if let Some(why) = status.strip_prefix("error ") {
                return Err(why.to_owned());
            }
            if let (None, Some(pid)) = (started, status.strip_prefix("pid ")) {
                started = pid.parse().ok().map(|pid| (pid, Instant::now()));
            }
        }
        if let Some((pid, since)) = started {
            if !alive(pid) {
                return Err(format!("{name} ended right after it started."));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let mut params = json!({"session_id": session});
            if let Some(id) = pinned_profile_id {
                params["profile_id"] = json!(id);
            }
            let shown = ask(&env.socket, "tab.status", params, &mut Patience::of(left));
            let shown = shown.ok().filter(|tab| tab["program"] == name);
            let mut settle = env.settle;
            if let Some(tab) = &shown {
                if !agent.reports_wait_and_failure()
                    || tab["status"] == "running"
                    || tab["status"] == "done"
                {
                    return Ok(false);
                }
                if tab["status"] == "failed" {
                    return Err(format!(
                        "{name} reported a failure. It may still run in the tab; read the tab before you start the work again."
                    ));
                }
                waits = tab["status"] == "waiting";
                settle = settle.saturating_mul(3);
            }
            if since.elapsed() >= settle {
                return Ok(waits);
            }
        }
        if Instant::now() >= deadline {
            return match started {
                Some(_) => Ok(waits),
                None => Err(format!(
                    "{name} did not start in the tab within {} seconds.",
                    env.launch_limit.as_secs()
                )),
            };
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub fn run(request: &Request, env: &Env) -> Result<Started, String> {
    start(request, env, &mut Patience::default()).map_err(|failed| failed.to_string())
}

/// The same, with what an error says about the tab.
pub(crate) fn start(
    request: &Request,
    env: &Env,
    patience: &mut Patience,
) -> Result<Started, Failed> {
    // Without `--role`, refuse `--writable` immediately and keep exact `origin/main` check order:
    // agent -> worktree name -> branch -> base -> agent_catalog -> session_name -> prompt -> caller -> git check-ref-format.
    let (checked, caller_id) = if request.role.is_none() {
        if request.writable {
            return Err("--writable can only be used with --role reviewer.".into());
        }
        let name = request.agent.as_deref().unwrap_or(AGENTS[0]);
        let agent = Agent::parse(name)
            .ok_or_else(|| format!("unknown agent {name:?}. Supported: {}.", AGENTS.join(", ")))?;
        discover::validate_worktree_name(&request.name)?;
        let branch = request.branch.as_deref().unwrap_or(&request.name);
        if branch.starts_with('-') {
            return Err(format!("{branch:?} is not a valid branch name.").into());
        }
        if let Some(base) = &request.base {
            discover::validate_git_ref("base", base)?;
        }
        let validation = crate::agent_catalog::validate(
            agent.name(),
            request.model.as_deref(),
            request.effort.as_deref(),
            &env.catalog,
        )?;
        if let Some(name) = request.session_name.as_deref() {
            crate::pane_name::checked(name)?;
        }
        let prompt = match (request.prompt.as_deref(), request.prompt_file.as_deref()) {
            (Some(_), Some(_)) => return Err("give --prompt or --prompt-file, not both.".into()),
            (Some(text), None) => Some(text.to_owned()),
            (None, Some(file)) => Some(read_prompt(file)?),
            (None, None) => None,
        };
        if let Some(prompt) = &prompt {
            check_prompt(agent, prompt)?;
        }
        let caller_id = crate::caller_identity(&env.socket)?.filter(|_| request.workspace_from_env);
        let valid = Command::new("git")
            .args(["check-ref-format", &format!("refs/heads/{branch}")])
            .status()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !valid.success() {
            return Err(format!("{branch:?} is not a valid branch name.").into());
        }
        (
            Checked {
                agent,
                model: request.model.clone(),
                effort: request.effort.clone(),
                role: None,
                read_only: None,
                pinned_profile_id: None,
                branch: branch.to_owned(),
                prompt,
                warnings: validation.warnings,
            },
            caller_id,
        )
    } else {
        // With `--role`, run offline checks before `profile.current`, `git`, or any mutating RPC.
        discover::validate_worktree_name(&request.name)?;
        let branch = request.branch.as_deref().unwrap_or(&request.name);
        if branch.starts_with('-') {
            return Err(format!("{branch:?} is not a valid branch name.").into());
        }
        if let Some(base) = &request.base {
            discover::validate_git_ref("base", base)?;
        }
        if request.writable
            && request.role.as_deref() != Some(crate::roles::AgentRole::Reviewer.as_str())
        {
            return Err("--writable can only be used with --role reviewer.".into());
        }
        let prompt = check_offline_agent_inputs(
            request.role.as_deref(),
            request.agent.as_deref(),
            request.model.as_deref(),
            request.effort.as_deref(),
            request.session_name.as_deref(),
            request.prompt.as_deref(),
            request.prompt_file.as_deref(),
        )?;
        let caller_id = crate::caller_identity(&env.socket)?.filter(|_| request.workspace_from_env);
        let selection = resolve_selection(
            request.role.as_deref(),
            request.agent.as_deref(),
            request.model.as_deref(),
            request.effort.as_deref(),
            env,
            patience,
        )?;
        (check(request, selection, prompt, &env.catalog)?, caller_id)
    };
    let pin = |mut params: Value| {
        if let Some(id) = &checked.pinned_profile_id {
            params["profile_id"] = json!(id);
        }
        params
    };
    let from_caller = caller_id.is_some();
    let workspace = if let Some((sid, _)) = caller_id {
        // Ask the window once so workspace name, folder and layout come from
        // the same atomic read. Never parse the returned name as an index.
        let listed = ask(
            &env.socket,
            "workspace.list",
            pin(json!({ "workspace_from_env": true })),
            patience,
        )
        .map_err(|failed| {
            failed.explained(|why| format!("cannot verify calling tab #{sid} workspace: {why}"))
        })?;
        let entry = listed
            .get("caller_workspace")
            .filter(|v| v.is_object())
            .ok_or_else(|| {
                format!(
                    "cannot verify calling tab #{sid} workspace: window did not return caller_workspace"
                )
            })?;
        let name = entry["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("cannot verify calling tab #{sid} workspace: missing workspace name")
            })?
            .to_owned();
        let folder = entry["folder"]
            .as_str()
            .ok_or_else(|| format!("workspace {name:?} has no folder"))?;
        let layout = entry["worktree_layout"]
            .as_str()
            .map(discover::WorktreeLayout::parse)
            .transpose()?
            .unwrap_or(discover::WorktreeLayout::Grouped);
        Workspace {
            selector: json!(name),
            name,
            folder: fs::canonicalize(folder)
                .map_err(|err| format!("folder {folder} is not accessible: {err}"))?,
            layout,
        }
    } else {
        let workspaces = ask(&env.socket, "workspace.list", pin(json!({})), patience)?;
        workspace(&workspaces, request.workspace.as_deref())?
    };
    let repo = repository(&env.cwd, &workspace, &request.name)?;
    let in_repo = |why: String| format!("{why}\nRepository: {}", repo.display());

    // Check Codex project rules against the actual target repository (not caller cwd)
    // before making any branch, worktree, or tab.
    if checked.read_only == Some(true) && checked.agent == Agent::Codex {
        let codex_home = codex_home_for_check(&env.catalog.extra_env);
        let project_dirs = crate::roles::codex_project_dirs(&repo);
        if let Some(reason) = crate::roles::codex_rules_refusal_in(
            codex_home.as_deref(),
            &project_dirs,
            Some(Path::new(crate::roles::CODEX_SYSTEM_RULES_DIR)),
        ) {
            return Err(in_repo(reason).into());
        }
    }

    // Rule 12 preflight: refuse a read-only caller before creating any branch or worktree.
    if let Ok(Some((sid, _))) = crate::caller_identity(&env.socket) {
        if let Ok(status) = ask(
            &env.socket,
            "tab.status",
            pin(json!({ "session_id": sid })),
            patience,
        ) {
            if status["read_only"].as_bool() == Some(true) {
                return Err(
                    crate::roles::check_read_only_caller_method("tab.open", &json!({}))
                        .unwrap_err()
                        .into(),
                );
            }
        }
    }

    let (_, target) =
        discover::worktree_target(&repo, &request.name, workspace.layout).map_err(in_repo)?;
    if target.parent().is_some_and(Path::is_symlink) {
        return Err(
            in_repo("refusing to follow a symlink at the worktree destination".into()).into(),
        );
    }
    if fs::symlink_metadata(&target).is_ok() {
        return Err(in_repo(format!("{} already exists.", target.display())).into());
    }
    let branch = checked.branch;
    if has_branch(env, &repo, &branch) {
        return Err(in_repo(format!("the branch {branch} already exists.")).into());
    }
    let tabs = ask(&env.socket, "tab.list", pin(json!({})), patience);
    let tabs = tabs.map_err(|failed| failed.explained(in_repo))?;
    // The name is that of the pane, whatever runs in it. Only `claude` takes
    // it on its command line too.
    let mut session_name = session_name(&tabs, &workspace.name, request);
    let args = checked.agent.build_args(
        Some(&session_name),
        checked.model.as_deref(),
        checked.effort.as_deref(),
        checked.prompt,
        checked.read_only == Some(true),
    );
    let ro_socket = fs::canonicalize(&env.socket).unwrap_or_else(|_| env.socket.clone());
    let ro_exe = fs::canonicalize(&env.exe).unwrap_or_else(|_| env.exe.clone());
    let ro_meta = (checked.read_only == Some(true)).then(|| {
        if checked.agent == Agent::Codex {
            json!({ "socket": ro_socket, "exe": ro_exe })
        } else {
            json!({ "socket": ro_socket })
        }
    });
    let launch = Launch::new(&env.temp, checked.agent, &args, ro_meta.as_ref()).map_err(in_repo)?;
    let line = format!(
        "{} {GROUP} {EXEC} {}",
        quoted(&env.exe)?,
        quoted(&launch.0)?
    );
    let (base, base_commit) = base(env, &repo, request.base.as_deref()).map_err(in_repo)?;
    add_worktree(env, &repo, &target, &branch, &base_commit).map_err(in_repo)?;

    let mut tab = None;
    let started = (|| {
        let worktree = fs::canonicalize(&target).map_err(|e| e.to_string())?;
        let mut params = pin(
            json!({"workspace": workspace.selector, "cwd": worktree, "cmd": line,
            "session_name": session_name}),
        );
        if from_caller {
            params["workspace_from_env"] = json!(true);
        }
        if request.background {
            params["focus"] = json!(false);
        }
        if checked.read_only == Some(true) {
            params["read_only"] = json!(true);
            params["read_only_agent"] = json!(checked.agent.name());
        }
        let opened = ask(&env.socket, "tab.open", params, patience)?;
        // An older window does not know the name: then only `claude` has it.
        if !checked.agent.passes_session_name() && opened["session_name"].as_str().is_none() {
            session_name.clear();
        }
        let session_id = opened["session_id"]
            .as_u64()
            .ok_or("the app opened no tab")?;
        tab = Some(session_id);
        let waits = wait_for_agent(
            env,
            &launch,
            session_id,
            checked.agent,
            checked.pinned_profile_id.as_deref(),
        )?;
        Ok::<_, Failed>((worktree, session_id, waits))
    })();
    let (worktree, session_id, waits) = started.map_err(|failed| {
        let maybe_tab = tab.is_some() || failed.outcome == Outcome::Unknown;
        let tab_label = match (tab, failed.outcome) {
            (Some(id), _) => format!("tab #{id}"),
            (None, Outcome::NotDone) => "no tab".to_owned(),
            // The folder with its arguments is removed when this returns, but
            // the agent can have started before that.
            (None, Outcome::Unknown) => {
                format!("and maybe a tab, with or without {}", checked.agent.name())
            }
        };
        let ro_note = if maybe_tab {
            match checked
                .role
                .and_then(|r| crate::roles::read_only_note_for(r, checked.read_only))
            {
                Some(note) => format!(" ({note})"),
                None => String::new(),
            }
        } else {
            String::new()
        };
        let out = failed.explained(|why| {
            in_repo(format!(
                "{why}\nLeft in place (nothing was deleted): worktree {}, branch {branch}, {tab_label}{ro_note}.",
                target.display()
            ))
        });
        if maybe_tab {
            if let Some(role) = checked.role {
                if let Some(ro) = checked.read_only {
                    return out.with_meta(json!({"role": role.as_str(), "read_only": ro}));
                }
            }
        }
        out
    })?;
    Ok(Started {
        repository: repo,
        worktree,
        branch,
        base,
        base_commit,
        workspace: workspace.name,
        session_id,
        session_name,
        agent: checked.agent.name().to_owned(),
        role: checked.role,
        read_only: checked.read_only,
        waits,
        warnings: checked.warnings,
    })
}

/// The program that the tab starts for `agent`: for `claude` that of its own
/// sign-in source, else the one in its `PATH`.
fn program_of(agent: Agent) -> Option<PathBuf> {
    let own = std::env::var(var!("AUTH_SOURCE")).is_ok_and(|source| source != "native");
    let named =
        std::env::var_os(var!("CLAUDE")).filter(|p| agent == Agent::Claude && own && !p.is_empty());
    if let Some(program) = named {
        return Some(program.into());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(agent.name()))
        .find(|path| {
            fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn report(dir: &Path, status: &str) {
    let fresh = dir.join(".status");
    if fs::write(&fresh, status).is_ok() {
        let _ = fs::rename(fresh, dir.join(STATUS));
    }
}

/// `wt exec <dir>`, in the new tab: becomes the agent. Returns only when it
/// cannot.
pub fn exec(dir: &Path) -> i32 {
    // Read `agent` and `read_only` BEFORE reading/removing `launch.json`:
    // `Launch::new` writes `agent` and `read_only` before `launch.json`, and
    // `Launch::drop` removes `launch.json` first, so timeout cleanup can never
    // strip `read_only` while `launch.json` is still present.
    let agent_name = match fs::read_to_string(dir.join(AGENT)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CLAUDE.to_owned(),
        read => read.unwrap_or_default(),
    };
    let ro_raw = match fs::read_to_string(dir.join(READ_ONLY)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Ok(text) => Some(Ok(text)),
        Err(e) => Some(Err(e)),
    };
    let file = dir.join(ARGUMENTS);
    let args = fs::read(&file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok());
    // Read once.
    let Some(mut args) = args.filter(|_| fs::remove_file(&file).is_ok()) else {
        let _ = fs::remove_file(dir.join(READ_ONLY));
        eprintln!("{CLI} {GROUP}: nothing to start; the command gave up.");
        return 1;
    };
    let _ = fs::remove_file(dir.join(READ_ONLY));
    let Some(agent) = Agent::parse(&agent_name) else {
        let why = format!("{agent_name:?} is not an agent that this {CLI} starts.");
        report(dir, &format!("error {why}"));
        eprintln!("{CLI} {GROUP}: {why}");
        return 1;
    };
    let Some(program) = program_of(agent) else {
        let why = format!(
            "{} is not installed: it is not in the PATH of the tab.",
            agent.name()
        );
        report(dir, &format!("error {why}"));
        eprintln!("{CLI} {GROUP}: {why}");
        return 127;
    };
    let read_only_meta: Option<Value> = match ro_raw {
        None => None,
        Some(Ok(text)) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => Some(v),
            _ => {
                let why = "read-only launch metadata is invalid; refusing to start weaker.";
                report(dir, &format!("error {why}"));
                eprintln!("{CLI} {GROUP}: {why}");
                return 1;
            }
        },
        Some(Err(e)) => {
            let why =
                format!("cannot read read-only launch metadata: {e}; refusing to start weaker.");
            report(dir, &format!("error {why}"));
            eprintln!("{CLI} {GROUP}: {why}");
            return 1;
        }
    };
    // Verify the version of the actual executable that will run here (Rule 5).
    if read_only_meta.is_some() {
        let Some(kind) = crate::agent_catalog::AgentKind::parse(agent.name()) else {
            let why = format!(
                "--role reviewer with {} is refused: unknown agent.",
                agent.name()
            );
            report(dir, &format!("error {why}"));
            eprintln!("{CLI} {GROUP}: {why}");
            return 1;
        };
        let path_env = std::env::var_os("PATH");
        let ver_out = match crate::roles::probe_program_version(&program, path_env.as_deref(), &[])
        {
            Ok(out) => out,
            Err(why) => {
                report(dir, &format!("error {why}"));
                eprintln!("{CLI} {GROUP}: {why}");
                return 1;
            }
        };
        if let Err(why) = crate::roles::check_read_only_version(kind, &ver_out) {
            report(dir, &format!("error {why}"));
            eprintln!("{CLI} {GROUP}: {why}");
            return 1;
        }
    }
    // Rush adds these to a `claude` that it runs. It does not run this one, and
    // these arguments have no settings of their own.
    let brief = std::env::var_os(var!("AGENT_CONTEXT")).as_deref() != Some(OsStr::from_bytes(b"0"));
    if let Some(ro_meta) = read_only_meta.as_ref().filter(|_| agent == Agent::Codex) {
        let Some(socket_str) = ro_meta["socket"].as_str().filter(|s| !s.is_empty()) else {
            let why =
                "read-only launch metadata is missing control socket; refusing to start weaker.";
            report(dir, &format!("error {why}"));
            eprintln!("{CLI} {GROUP}: {why}");
            return 1;
        };
        let Some(exe_str) = ro_meta["exe"].as_str().filter(|s| !s.is_empty()) else {
            let why =
                "read-only launch metadata is missing executable path; refusing to start weaker.";
            report(dir, &format!("error {why}"));
            eprintln!("{CLI} {GROUP}: {why}");
            return 1;
        };
        let mcp_args =
            match crate::roles::codex_read_only_mcp_args(Path::new(exe_str), Path::new(socket_str))
            {
                Ok(a) => a,
                Err(e) => {
                    let why = format!("{e}; refusing to start weaker.");
                    report(dir, &format!("error {why}"));
                    eprintln!("{CLI} {GROUP}: {why}");
                    return 1;
                }
            };
        let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
        args.splice(at..at, mcp_args);
        if brief {
            let offered = std::env::var(crate::start_hook::ARGS).unwrap_or_default();
            let added = crate::start_hook::launch_args_for(&offered, agent.name(), &args);
            args.splice(0..0, added);
        }
    } else if let Some(ro_meta) = read_only_meta.as_ref().filter(|_| agent == Agent::Claude) {
        let Some(socket_str) = ro_meta["socket"].as_str().filter(|s| !s.is_empty()) else {
            let why =
                "read-only launch metadata is missing control socket; refusing to start weaker.";
            report(dir, &format!("error {why}"));
            eprintln!("{CLI} {GROUP}: {why}");
            return 1;
        };
        let worktree = match ro_meta["cwd"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
        {
            Some(cwd) => cwd,
            None => match std::env::current_dir().and_then(fs::canonicalize) {
                Ok(cwd) => cwd,
                Err(e) => {
                    let why = format!("cannot resolve working directory for read-only sandbox: {e}; refusing to start weaker.");
                    report(dir, &format!("error {why}"));
                    eprintln!("{CLI} {GROUP}: {why}");
                    return 1;
                }
            },
        };
        let ro_settings = crate::roles::claude_read_only_settings(&worktree, Path::new(socket_str));
        let base_settings = if brief {
            std::env::var(var!("CLAUDE_SETTINGS")).unwrap_or_default()
        } else {
            String::new()
        };
        let merged = crate::roles::merge_claude_settings(&base_settings, &ro_settings);
        let mut more = Vec::new();
        if brief {
            more.extend(["--append-system-prompt".to_owned(), AGENT_BRIEF.to_owned()]);
        }
        more.extend(["--settings".to_owned(), merged.to_string()]);
        let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
        args.splice(at..at, more);
    } else if brief {
        match agent {
            Agent::Claude => {
                let mut more = vec!["--append-system-prompt".to_owned(), AGENT_BRIEF.to_owned()];
                let settings = std::env::var(var!("CLAUDE_SETTINGS")).ok();
                if let Some(settings) = settings.filter(|text| !text.trim().is_empty()) {
                    more.extend(["--settings".to_owned(), settings]);
                }
                let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
                args.splice(at..at, more);
            }
            // `agy` and `codex` get the text by their start hook, omitting any
            // isolation flag already present before `--` via `once_flags`.
            Agent::Agy | Agent::Codex => {
                let offered = std::env::var(crate::start_hook::ARGS).unwrap_or_default();
                let added = crate::start_hook::launch_args_for(&offered, agent.name(), &args);
                args.splice(0..0, added);
            }
        }
    }
    report(dir, &format!("pid {}", std::process::id()));
    let mut command = Command::new(&program);
    // It has the text in its system prompt, so the hook is not to give it too.
    if agent == Agent::Claude && brief {
        command.env_remove(crate::start_hook::MARK);
    }
    if agent == Agent::Agy {
        if let Some(shims_dir) = std::env::var_os("RUSH_SHIM_DIR").filter(|s| !s.is_empty()) {
            let shims_dir = PathBuf::from(shims_dir);
            let decision = match crate::agy_shell::real_shim_dir(&shims_dir) {
                Some(real_dir) => {
                    let settings = std::env::var_os("HOME")
                        .filter(|h| !h.is_empty())
                        .and_then(|home| crate::agy_shell::read_settings(Path::new(&home)));
                    crate::agy_shell::decide(settings.as_deref(), &args, &shims_dir, &real_dir)
                }
                None => crate::agy_shell::Decision::LeaveOutRush,
            };
            if decision == crate::agy_shell::Decision::LeaveOutRush {
                if let Some(path) = std::env::var_os("PATH") {
                    let stripped = crate::agy_shell::strip_shims_from_path(&path, &shims_dir);
                    command.env("PATH", stripped);
                }
                let shell = std::env::var_os("SHELL");
                let login = std::env::var_os("RUSH_LOGIN_SHELL");
                if let Some(real_shell) = crate::agy_shell::real_shell_if_shim(
                    shell.as_deref(),
                    &shims_dir,
                    login.as_deref(),
                ) {
                    command.env("SHELL", real_shell);
                }
            }
        }
    }
    let why = command.args(args).exec();
    report(
        dir,
        &format!("error cannot start {}: {why}", program.display()),
    );
    eprintln!("{CLI} {GROUP}: cannot start {}: {why}", program.display());
    126
}

/// The arguments of the MCP tool.
pub fn request_from_tool(args: &Map<String, Value>) -> Result<Request, String> {
    let mut request = Request::default();
    for (key, value) in args {
        if key == "background" {
            request.background = value.as_bool().ok_or("'background' must be a boolean.")?;
            continue;
        }
        if key == "writable" {
            request.writable = value.as_bool().ok_or("'writable' must be a boolean.")?;
            continue;
        }
        let text = value
            .as_str()
            .ok_or_else(|| format!("'{key}' must be a string."))?
            .to_owned();
        match key.as_str() {
            "name" => request.name = text,
            "workspace" => request.workspace = Some(text),
            "branch" => request.branch = Some(text),
            "base" => request.base = Some(text),
            "role" => request.role = Some(text),
            "agent" => request.agent = Some(text),
            "model" => request.model = Some(text),
            "effort" => request.effort = Some(text),
            "session_name" => request.session_name = Some(text),
            "prompt" => request.prompt = Some(text),
            "prompt_file" => request.prompt_file = Some(text.into()),
            _ => return Err(format!("unknown argument '{key}'.")),
        }
    }
    if request.name.is_empty() {
        return Err("'name' is required.".into());
    }
    Ok(request)
}

/// What `rusterm tab open --cwd <dir> --agent <agent>` (#494) asks for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TabOpenRequest {
    pub cwd: String,
    pub role: Option<String>,
    /// Explicit user opt-in allowing write access for `--role reviewer` (#515).
    pub writable: bool,
    pub agent: Option<String>,
    pub workspace: Option<Value>,
    pub workspace_from_env: bool,
    pub auth_source: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session_name: Option<String>,
    pub prompt: Option<String>,
    pub prompt_file: Option<PathBuf>,
    pub focus: Option<bool>,
}

/// The opened tab and agent state returned by [`start_in_folder`].
#[derive(Clone, Debug, PartialEq)]
pub struct OpenedAgentTab {
    pub tab: Value,
    pub agent: String,
    pub role: Option<crate::roles::AgentRole>,
    /// Resolved write-mode flag (`Some(true)` for read-only reviewer,
    /// `Some(false)` for writable reviewer opt-in or planner, `None` otherwise).
    pub read_only: Option<bool>,
    pub cwd: PathBuf,
    pub session_id: u64,
    pub workspace: String,
    pub session_name: String,
    pub waits: bool,
    pub warnings: Vec<String>,
}

impl OpenedAgentTab {
    pub fn text(&self) -> String {
        let mut text = format!(
            "Started {} in existing folder.\n  folder      {}\n  tab         #{} in '{}'\n",
            self.agent,
            self.cwd.display(),
            self.session_id,
            self.workspace,
        );
        if !self.session_name.is_empty() {
            text.push_str(&format!("  session     {}\n", self.session_name));
        }
        if let Some(role) = self.role {
            match crate::roles::read_only_note_for(role, self.read_only) {
                Some(note) => text.push_str(&format!("  role        {} ({note})\n", role.as_str())),
                None => text.push_str(&format!("  role        {}\n", role.as_str())),
            }
        }
        if self.waits {
            text.push_str(&format!(
                "The tab waits for you: {} asks something before it goes on.\n",
                self.agent
            ));
        }
        text
    }

    pub fn json(&self) -> Value {
        let mut out = self.tab.clone();
        if let Some(obj) = out.as_object_mut() {
            obj.insert("agent".into(), json!(self.agent));
            if let Some(role) = self.role {
                obj.insert("role".into(), json!(role.as_str()));
                if let Some(ro) = self.read_only {
                    obj.insert("read_only".into(), json!(ro));
                }
            }
            if self.waits {
                obj.insert("waits_for_user".into(), json!(true));
            }
            if !self.warnings.is_empty() {
                obj.insert("warnings".into(), json!(self.warnings));
            }
        }
        out
    }
}

/// Validates and canonicalizes an absolute or `~` directory for
/// `tab open --agent` using the shared [`crate::expand_dir_path`] rules.
/// Rejects raw or symlink-resolved paths with leading/trailing whitespace so
/// `tab.open` cannot trim them into a sibling directory.
fn resolve_existing_cwd(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("missing or empty --cwd: give an existing directory.".into());
    }
    if raw != raw.trim() {
        return Err(format!(
            "cwd {raw:?} has leading or trailing whitespace and cannot be passed safely to tab.open."
        ));
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let cwd = crate::expand_dir_path(raw, home.as_deref(), None)
        .map_err(|e| format!("cwd {raw:?}: {e}"))?;
    if cwd.to_str().is_none_or(|text| text != text.trim()) {
        return Err(format!(
            "resolved cwd {:?} has leading or trailing whitespace and cannot be passed safely to tab.open.",
            cwd.display()
        ));
    }
    Ok(cwd)
}

/// Validates `--cwd` and canonicalizes absolute/`~` paths once. Relative paths
/// stay `None` so `tab.open` resolves them against `workspace.folder.or(HOME)`.
fn validate_and_resolve_tab_cwd(raw: &str) -> Result<Option<PathBuf>, String> {
    if raw.trim().is_empty() {
        return Err("missing or empty --cwd: give an existing directory.".into());
    }
    if raw != raw.trim() {
        return Err(format!(
            "cwd {raw:?} has leading or trailing whitespace and cannot be passed safely to tab.open."
        ));
    }
    let is_relative = raw != "~" && !raw.starts_with("~/") && !raw.starts_with('/');
    if is_relative {
        Ok(None)
    } else {
        Ok(Some(resolve_existing_cwd(raw)?))
    }
}

/// Starts an interactive agent in an existing folder (#494).
pub fn open_in_folder(request: &TabOpenRequest, env: &Env) -> Result<OpenedAgentTab, String> {
    start_in_folder(request, env, &mut Patience::default()).map_err(|failed| failed.to_string())
}

/// Starts an interactive agent in an existing folder via `tab.open` + `wt exec`
/// (#494), without calling `git` or creating any folder/branch/worktree.
pub(crate) fn start_in_folder(
    request: &TabOpenRequest,
    env: &Env,
    patience: &mut Patience,
) -> Result<OpenedAgentTab, Failed> {
    if let Some(source) = &request.auth_source {
        if !matches!(source.as_str(), "native" | "oauth" | "api_key") {
            return Err("Use native, oauth or api_key".into());
        }
    }
    // Without `--role`, keep exact `origin/main` order and require `--agent`
    // (never auto-default to `claude`).
    let (selection, prompt, warnings, local_cwd, read_only, from_caller) = if request.role.is_none()
    {
        if request.writable {
            return Err("--writable can only be used with --role reviewer.".into());
        }
        let Some(agent_name) = request.agent.as_deref() else {
            return Err("'agent' or 'role' is required.".into());
        };
        let agent = Agent::parse(agent_name).ok_or_else(|| {
            format!(
                "unknown agent {agent_name:?}. Supported: {}.",
                AGENTS.join(", ")
            )
        })?;
        let selection = LaunchSelection {
            agent,
            model: request.model.clone(),
            effort: request.effort.clone(),
            role: None,
            pinned_profile_id: None,
            profile_auth_source: None,
        };
        let validation = crate::agent_catalog::validate(
            agent.name(),
            selection.model.as_deref(),
            selection.effort.as_deref(),
            &env.catalog,
        )?;
        if let Some(name) = request.session_name.as_deref() {
            crate::pane_name::checked(name)?;
        }
        let prompt = match (request.prompt.as_deref(), request.prompt_file.as_deref()) {
            (Some(_), Some(_)) => return Err("give --prompt or --prompt-file, not both.".into()),
            (Some(text), None) => Some(text.to_owned()),
            (None, Some(file)) => Some(read_prompt(file)?),
            (None, None) => None,
        };
        if let Some(prompt) = &prompt {
            check_prompt(agent, prompt)?;
        }
        let from_caller = if request.workspace_from_env {
            crate::caller_identity(&env.socket)?.is_some()
        } else {
            false
        };
        let local_cwd = validate_and_resolve_tab_cwd(&request.cwd)?;
        (
            selection,
            prompt,
            validation.warnings,
            local_cwd,
            None,
            from_caller,
        )
    } else {
        if request.writable
            && request.role.as_deref() != Some(crate::roles::AgentRole::Reviewer.as_str())
        {
            return Err("--writable can only be used with --role reviewer.".into());
        }
        let prompt = check_offline_agent_inputs(
            request.role.as_deref(),
            request.agent.as_deref(),
            request.model.as_deref(),
            request.effort.as_deref(),
            request.session_name.as_deref(),
            request.prompt.as_deref(),
            request.prompt_file.as_deref(),
        )?;
        let from_caller = if request.workspace_from_env {
            crate::caller_identity(&env.socket)?.is_some()
        } else {
            false
        };
        // Resolve cwd ONCE before querying `profile.current` so a symlink flipped
        // while waiting cannot redirect the launch to another folder.
        let local_cwd = validate_and_resolve_tab_cwd(&request.cwd)?;
        let selection = resolve_selection(
            request.role.as_deref(),
            request.agent.as_deref(),
            request.model.as_deref(),
            request.effort.as_deref(),
            env,
            patience,
        )?;
        let (warnings, read_only) = check_agent_options(
            &selection,
            request.auth_source.as_deref(),
            request.writable,
            prompt.as_deref(),
            &env.catalog,
            local_cwd.as_deref(),
        )?;
        // When `--cwd` is relative and Codex runs read-only, resolve the target
        // workspace's folder and check project `.codex/rules` there before tab.open.
        if read_only == Some(true) && selection.agent == Agent::Codex && local_cwd.is_none() {
            let mut ws_params = Map::new();
            if let Some(id) = &selection.pinned_profile_id {
                ws_params.insert("profile_id".into(), json!(id));
            }
            let listed = ask(
                &env.socket,
                "workspace.list",
                Value::Object(ws_params),
                patience,
            )?;
            let target_base = listed["workspaces"]
                .as_array()
                .and_then(|list| {
                    if let Some(sel) = &request.workspace {
                        if let Some(idx) = sel.as_u64() {
                            return list.get(idx as usize);
                        }
                        if let Some(name) = sel.as_str() {
                            return list.iter().find(|w| w["name"].as_str() == Some(name));
                        }
                    }
                    list.iter().find(|w| w["selected"].as_bool() == Some(true))
                })
                .and_then(|w| w["folder"].as_str())
                .map(PathBuf::from)
                .or_else(|| {
                    env.catalog
                        .extra_env
                        .iter()
                        .rev()
                        .find(|(k, _)| k == "HOME")
                        .map(|(_, v)| PathBuf::from(v))
                        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                });
            let Some(base) = target_base else {
                return Err(
                    "--role reviewer with codex is refused: cannot resolve target folder to inspect project .codex/rules. Pass an absolute --cwd or --writable."
                        .into(),
                );
            };
            let target_dir = base.join(&request.cwd);
            let codex_home = codex_home_for_check(&env.catalog.extra_env);
            let project_dirs = crate::roles::codex_project_dirs(&target_dir);
            if let Some(reason) = crate::roles::codex_rules_refusal_in(
                codex_home.as_deref(),
                &project_dirs,
                Some(Path::new(crate::roles::CODEX_SYSTEM_RULES_DIR)),
            ) {
                return Err(reason.into());
            }
        }
        (
            selection,
            prompt,
            warnings,
            local_cwd,
            read_only,
            from_caller,
        )
    };
    let agent = selection.agent;
    let args = agent.build_args(
        request.session_name.as_deref(),
        selection.model.as_deref(),
        selection.effort.as_deref(),
        prompt,
        read_only == Some(true),
    );
    let ro_socket = fs::canonicalize(&env.socket).unwrap_or_else(|_| env.socket.clone());
    let ro_exe = fs::canonicalize(&env.exe).unwrap_or_else(|_| env.exe.clone());
    let ro_meta = (read_only == Some(true)).then(|| {
        let mut obj = json!({ "socket": ro_socket });
        if agent == Agent::Codex {
            obj["exe"] = json!(ro_exe);
        } else if let Some(dir) = &local_cwd {
            obj["cwd"] = json!(dir);
        }
        obj
    });
    let launch = Launch::new(&env.temp, agent, &args, ro_meta.as_ref())?;
    let line = format!(
        "{} {GROUP} {EXEC} {}",
        quoted(&env.exe)?,
        quoted(&launch.0)?
    );
    let mut params = Map::new();
    if let Some(id) = &selection.pinned_profile_id {
        params.insert("profile_id".into(), json!(id));
    }
    if let Some(ws) = &request.workspace {
        params.insert("workspace".into(), ws.clone());
    }
    if from_caller {
        params.insert("workspace_from_env".into(), json!(true));
    }
    match &local_cwd {
        Some(dir) => params.insert("cwd".into(), json!(dir)),
        None => params.insert("cwd".into(), json!(request.cwd)),
    };
    params.insert("cmd".into(), json!(line));
    if let Some(source) = &request.auth_source {
        params.insert("auth_source".into(), json!(source));
    }
    if let Some(name) = &request.session_name {
        params.insert("session_name".into(), json!(name));
    }
    if read_only == Some(true) {
        params.insert("read_only".into(), json!(true));
        params.insert("read_only_agent".into(), json!(agent.name()));
    }
    if request.focus == Some(false) {
        params.insert("focus".into(), json!(false));
    }

    let mut tab = None;
    let mut actual_cwd = local_cwd
        .clone()
        .unwrap_or_else(|| PathBuf::from(&request.cwd));
    let started = (|| {
        let opened = ask(&env.socket, "tab.open", Value::Object(params), patience)?;
        if let Some(path) = opened["path"].as_str().filter(|p| !p.is_empty()) {
            actual_cwd = PathBuf::from(path);
        }
        let session_id = opened["session_id"]
            .as_u64()
            .ok_or("the app opened no tab")?;
        tab = Some(session_id);
        let waits = wait_for_agent(
            env,
            &launch,
            session_id,
            agent,
            selection.pinned_profile_id.as_deref(),
        )?;
        Ok::<_, Failed>((opened, session_id, waits))
    })();
    let (opened, session_id, waits) = started.map_err(|failed| {
        let maybe_tab = tab.is_some() || failed.outcome == Outcome::Unknown;
        let tab_note = match (tab, failed.outcome) {
            (Some(id), _) => format!("tab #{id}"),
            (None, Outcome::NotDone) => "no tab".to_owned(),
            (None, Outcome::Unknown) => {
                format!("and maybe a tab, with or without {}", agent.name())
            }
        };
        let ro_note = if maybe_tab {
            match selection
                .role
                .and_then(|r| crate::roles::read_only_note_for(r, read_only))
            {
                Some(note) => format!(" ({note})"),
                None => String::new(),
            }
        } else {
            String::new()
        };
        let out = failed.explained(|why| {
            format!(
                "{why}\nFolder untouched ({}): {tab_note}{ro_note}.",
                actual_cwd.display()
            )
        });
        if maybe_tab {
            if let Some(role) = selection.role {
                if let Some(ro) = read_only {
                    return out.with_meta(json!({"role": role.as_str(), "read_only": ro}));
                }
            }
        }
        out
    })?;
    let workspace = opened["workspace"].as_str().unwrap_or_default().to_owned();
    let session_name = opened["session_name"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    Ok(OpenedAgentTab {
        tab: opened,
        agent: agent.name().to_owned(),
        role: selection.role,
        read_only,
        cwd: actual_cwd,
        session_id,
        workspace,
        session_name,
        waits,
        warnings,
    })
}

/// Parses MCP `rusterm_open_tab` arguments when an agent launch is requested
/// (#494).
pub fn tab_open_from_tool(args: &Map<String, Value>) -> Result<TabOpenRequest, String> {
    let mut request = TabOpenRequest::default();
    let mut has_cwd = false;
    let mut has_agent = false;
    let mut has_role = false;
    for (key, value) in args {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "workspace" => {
                if !value.is_string() && value.as_u64().is_none() {
                    return Err(
                        "'workspace' must be a workspace name (string) or 0-based index (integer)."
                            .into(),
                    );
                }
                request.workspace = Some(value.clone());
            }
            "focus" => {
                let focus = value.as_bool().ok_or("'focus' must be a boolean.")?;
                request.focus = Some(focus);
            }
            "writable" => {
                let writable = value.as_bool().ok_or("'writable' must be a boolean.")?;
                request.writable = writable;
            }
            "reuse_existing" => {
                let reuse = value
                    .as_bool()
                    .ok_or("'reuse_existing' must be a boolean.")?;
                if reuse {
                    return Err(
                        "'reuse_existing' cannot be combined with 'agent' or 'role'.".into(),
                    );
                }
            }
            "cmd" | "worktree" | "branch" | "base" => {
                return Err(format!(
                    "'{key}' cannot be combined with 'agent' or 'role'."
                ));
            }
            "cwd" | "role" | "agent" | "auth_source" | "model" | "effort" | "session_name"
            | "prompt" | "prompt_file" => {
                let text = value
                    .as_str()
                    .ok_or_else(|| format!("'{key}' must be a string."))?
                    .to_owned();
                match key.as_str() {
                    "cwd" => {
                        has_cwd = true;
                        request.cwd = text;
                    }
                    "role" => {
                        has_role = true;
                        request.role = Some(text);
                    }
                    "agent" => {
                        has_agent = true;
                        request.agent = Some(text);
                    }
                    "auth_source" => request.auth_source = Some(text),
                    "model" => request.model = Some(text),
                    "effort" => request.effort = Some(text),
                    "session_name" => request.session_name = Some(text),
                    "prompt" => request.prompt = Some(text),
                    "prompt_file" => request.prompt_file = Some(text.into()),
                    _ => unreachable!(),
                }
            }
            _ => return Err(format!("unknown argument '{key}'.")),
        }
    }
    if !has_agent && !has_role {
        return Err(
            "'agent' or 'role' is required when using 'model', 'effort', 'prompt', or 'prompt_file'."
                .into(),
        );
    }
    if !has_cwd || request.cwd.trim().is_empty() {
        return Err("'cwd' is required when starting an agent or role.".into());
    }
    Ok(request)
}
