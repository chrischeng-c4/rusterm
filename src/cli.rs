//! Zero-dependency CLI frontend and Unix-socket client for controlling a
//! running Rusterm instance.
//!
//! When invoked without a recognized subcommand (for example `rusterm`,
//! `rusterm --sample`, or `rusterm --smoke`), [`maybe_run`] returns `None` so
//! `main` proceeds to launch the GUI window normally.

use crate::names::{APP, CLI};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::caller::{Failed, Outcome, Patience};
use crate::sort::SortOrder;
use crate::tab_id::TabRef;

/// Only this short, static part of the guide is included at agent startup.
pub(crate) const AGENT_BRIEF: &str = include_str!("../docs/agent-context.md");

/// Default Unix domain socket path for the current user:
/// `/tmp/rusterm-ctl-<euid>.sock`.
pub fn default_socket_path() -> PathBuf {
    crate::control::default_socket_path()
}

/// Resolves the Rusterm control socket path from `RUSTERM_SOCKET` (when set and
/// non-empty) or falls back to [`default_socket_path`].
pub fn socket_path() -> PathBuf {
    crate::control::client_socket_path()
}

pub(crate) fn env_default_workspace() -> Option<String> {
    std::env::var(crate::names::var!("WORKSPACE"))
        .ok()
        .filter(|_| crate::is_tab_owner(&socket_path(), crate::names::var!("TAB_SOCKET")))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Sends a single newline-delimited JSON-RPC request over the Rusterm control
/// Unix socket and returns the `result` value on success.
pub fn send_request(socket: &Path, method: &str, params: Value) -> Result<Value, String> {
    request(socket, method, params, &mut Patience::default()).map_err(|failed| failed.to_string())
}

/// The same, with what an error says about the command.
pub(crate) fn request(
    socket: &Path,
    method: &str,
    mut params: Value,
    patience: &mut Patience,
) -> Result<Value, Failed> {
    add_caller(socket, &mut params)?;
    crate::caller::ask(socket, method, params, patience)
}

/// Says in `params` which tab asks, when the command runs in one of the window
/// at `socket`.
pub(crate) fn add_caller(socket: &Path, params: &mut Value) -> Result<(), String> {
    if let Some(obj) = params.as_object_mut() {
        // Session scope comes from the client process, not MCP arguments.
        obj.remove("_caller");
        // Another instance must treat this tab as an external client.
        if let Some((id, profile)) = crate::caller_identity(socket)? {
            obj.insert(
                "_caller".into(),
                json!({"session_id": id, "profile_id": profile}),
            );
        }
    }
    Ok(())
}

/// Sends a CLI RPC request: attaches `_caller` when running inside a tab of
/// `socket`, or omits `*_from_env` flags when running in an external shell so
/// the window resolves the workspace name as before.
fn send_cli_request(
    socket: &Path,
    method: &str,
    mut params: Value,
    patience: &mut Patience,
) -> Result<Value, Failed> {
    if let Some(obj) = params.as_object_mut() {
        // Session scope comes from the client process, not arguments.
        obj.remove("_caller");
        // Another instance must treat this tab as an external client.
        if let Some((id, profile)) = crate::caller_identity(socket)? {
            obj.insert(
                "_caller".into(),
                json!({"session_id": id, "profile_id": profile}),
            );
        } else {
            obj.remove("workspace_from_env");
            obj.remove("caller_workspace_from_env");
        }
    }
    crate::caller::ask(socket, method, params, patience)
}

/// [`request`] for a command that a person or a script started: it says once
/// on `stderr` that it still waits.
fn ask_and_say<T>(stderr: &mut impl Write, ask: impl FnOnce(&mut Patience) -> T) -> T {
    let mut waiting = || {
        let _ = writeln!(stderr, "{APP} has not answered yet, still waiting.");
    };
    ask(&mut Patience::of_a_command(&mut waiting))
}

/// Writes the error of a command, and returns its exit code. The object is only
/// for the case that nobody knows: a script that reads the output of another
/// error gets nothing, as before #354.
fn failed(
    who: &str,
    failed: &Failed,
    json: bool,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    let text = failed.to_string();
    let _ = writeln!(stderr, "{who}: {text}");
    if json && (failed.outcome == Outcome::Unknown || failed.meta.is_some()) {
        write_pretty_fallback(&failed.as_json(&text), stdout);
    }
    failed.outcome.exit_code()
}

/// Which help text to display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelpTopic {
    Ask,
    Main,
    Pipeline,
    Agent,
    Tty,
    Restart,
    Update,
    Setup,
    Worktree,
    Workspace,
    Tab,
    Mcp,
}

/// A parsed RPC invocation ready to send to the control socket.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcCall {
    pub method: &'static str,
    pub params: Value,
    pub json: bool,
}

/// Parsed CLI command.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// `ask [--timeout SECONDS] [--to <tab>]`.
    Ask {
        timeout: Option<std::time::Duration>,
        to: Option<String>,
    },
    /// The hook of an agent's own question tool (#469), with what follows it.
    AskHook(Vec<String>),
    /// Turn-boundary hook for background-work handover (#567).
    TurnHook(Vec<String>),
    Help(HelpTopic),
    Pipeline(Vec<String>),
    Tty(Vec<String>),
    Version {
        json: bool,
    },
    Restart,
    /// `rusterm update` (docs/update.md).
    Update(crate::update::Options),
    /// `rusterm setup permission` (docs/setup-permission.md).
    SetupPermission(crate::setup_permission::Options),
    /// Whether the caller runs in a tab.
    Inside {
        json: bool,
    },
    Mcp,
    /// A new worktree, tab and agent (`docs/new-work.md`).
    NewWork {
        request: crate::new_work::Request,
        json: bool,
    },
    /// Open a fresh tab in an existing folder with an interactive agent (#494).
    OpenAgentTab {
        request: crate::new_work::TabOpenRequest,
        json: bool,
    },
    /// The line of the new tab: becomes the agent.
    StartAgent(PathBuf),
    Rpc(RpcCall),
    /// Query or inspect cached agent model and effort lists (#516).
    AgentModels {
        agent: Option<crate::agent_catalog::AgentKind>,
        refresh: bool,
        json: bool,
    },
    /// Inspect or (on explicit user command) update Profile role defaults (#519).
    ProfileRoles {
        profile: Option<String>,
        action: ProfileRolesAction,
        json: bool,
    },
    /// Move again from the old installation (docs/rename.md, 4.10).
    MoveIn {
        yes: bool,
    },
    /// The way back to the old installation (4.7).
    MoveBack,
}

/// Dispatches CLI subcommands when present.
///
/// Returns `None` when `args` does not invoke a CLI subcommand (e.g.
/// `["rusterm"]`, `["rusterm", "--sample"]`, `["rusterm", "--smoke"]`), allowing
/// the caller to start the GUI normally.
pub fn maybe_run(args: &[String]) -> Option<i32> {
    let default_ws = env_default_workspace();
    let parsed = parse_command(args, default_ws.as_deref())?;
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    match parsed {
        Ok(Command::Mcp) => Some(crate::mcp::run_stdio()),
        other => Some(execute_parsed(
            other,
            &socket_path(),
            &mut stdout,
            &mut stderr,
        )),
    }
}

/// Runs the CLI against an explicit socket path, default workspace, and I/O
/// writers. Useful for integration tests without mutating global env vars.
pub fn run_with_io<W: Write, E: Write>(
    args: &[String],
    socket: &Path,
    default_workspace: Option<&str>,
    stdout: &mut W,
    stderr: &mut E,
) -> Option<i32> {
    let parsed = parse_command(args, default_workspace)?;
    Some(execute_parsed(parsed, socket, stdout, stderr))
}

/// Action for `rusterm profile roles`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileRolesAction {
    List,
    Set {
        role: crate::roles::AgentRole,
        agent: String,
        model: Option<String>,
        effort: Option<String>,
    },
    Reset {
        role: crate::roles::AgentRole,
    },
}

fn execute_parsed<W: Write, E: Write>(
    parsed: Result<Command, String>,
    socket: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    match parsed {
        Ok(Command::Help(topic)) => {
            let _ = write!(stdout, "{}", help_text(topic));
            if crate::hive::enabled() {
                let _ = match topic {
                    HelpTopic::Main => write!(
                        stdout,
                        "\nHIVE PREVIEW:\n  {CLI} pipeline <subcommand>    Submit and monitor local Hive workflows\n  \
                         'pipeline' ends with 1 for each error, also when it is not known.\n"
                    ),
                    HelpTopic::Agent => {
                        write!(stdout, "\n{}", include_str!("../docs/agent-pipeline.md"))
                    }
                    _ => Ok(()),
                };
            }
            0
        }
        Ok(Command::Version { json }) => {
            use crate::build_info::{components, rush_for_query, version_json, RUSTERM};
            let rush = rush_for_query();
            if json {
                let info = version_json(rush.as_deref(), crate::daemon::DAEMON_PROTOCOL_VERSION);
                let _ = writeln!(stdout, "{info}");
            } else {
                let _ = writeln!(stdout, "{CLI} {}", RUSTERM);
                if let (Some(tag), Some(sha)) = (
                    option_env!(crate::names::var!("RUSH_TAG")),
                    option_env!(crate::names::var!("RUSH_SHA")),
                ) {
                    let _ = writeln!(stdout, "Rush pair {tag}@{sha}");
                }
                for (name, version) in components(rush.as_deref()) {
                    let _ = writeln!(stdout, "{name} {version}");
                }
            }
            0
        }
        Ok(Command::Restart) => restart_from_cli(socket, stdout, stderr),
        Ok(Command::Update(options)) => crate::update_cli::run(&options, stdout, stderr),
        Ok(Command::SetupPermission(options)) => {
            crate::setup_permission::run_cli(&options, stdout, stderr)
        }
        Ok(Command::Inside { json }) => say_inside(json, stdout),
        Ok(Command::Tty(argv)) => match crate::tty::run(socket, argv) {
            Ok((status, code)) => {
                let _ = writeln!(stdout, "{CLI} tty {status} (exit {code})");
                code
            }
            Err(err) => {
                let _ = writeln!(stderr, "{CLI} tty: {err}");
                125
            }
        },
        Ok(Command::Pipeline(_)) if !crate::hive::enabled() => {
            let _ = writeln!(stderr, "{CLI} pipeline: {}", crate::hive::DISABLED);
            1
        }
        Ok(Command::Pipeline(args)) => match crate::hive::cli::execute(&args) {
            Ok(output) => {
                let _ = writeln!(stdout, "{output}");
                0
            }
            Err(err) => {
                let _ = writeln!(stderr, "{CLI} pipeline: {err}");
                1
            }
        },
        Ok(Command::Mcp) => crate::mcp::run_stdio(),
        Ok(Command::AskHook(args)) => {
            crate::ask::hook::run(socket, &args, &mut io::stdin().lock(), stdout)
        }
        Ok(Command::TurnHook(args)) => crate::turn_over::run_cli(&args, &mut io::stdin().lock()),
        Ok(Command::Ask { timeout, to }) => crate::ask::run_cli(
            socket,
            timeout,
            to,
            &mut std::io::stdin().lock(),
            stdout,
            stderr,
        ),
        Ok(Command::AgentModels {
            agent,
            refresh,
            json,
        }) => {
            let env = crate::agent_catalog::Env::current();
            let agents: Vec<_> = match agent {
                Some(kind) => vec![kind],
                None => crate::agent_catalog::AgentKind::ALL.to_vec(),
            };
            let catalogs: Vec<_> = agents
                .into_iter()
                .map(|kind| crate::agent_catalog::load(kind, &env, refresh))
                .collect();
            if json {
                let value = json!({
                    "agents": catalogs.iter().map(crate::agent_catalog::AgentCatalog::json).collect::<Vec<_>>()
                });
                write_pretty_fallback(&value, stdout);
            } else {
                for catalog in &catalogs {
                    let _ = write!(stdout, "{}", catalog.text());
                }
            }
            0
        }
        Ok(Command::ProfileRoles {
            profile,
            action,
            json,
        }) => {
            let mut warnings = Vec::new();
            let mut params = Map::new();
            if let Some(p) = profile {
                params.insert("profile".into(), Value::String(p));
            }
            match action {
                ProfileRolesAction::List => {}
                ProfileRolesAction::Set {
                    role,
                    agent,
                    model,
                    effort,
                } => {
                    let catalog_env = crate::agent_catalog::Env::current();
                    let validation = match crate::agent_catalog::validate(
                        &agent,
                        model.as_deref(),
                        effort.as_deref(),
                        &catalog_env,
                    ) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = writeln!(stderr, "error: {err}");
                            return 1;
                        }
                    };
                    warnings.extend(validation.warnings);
                    if let Some(w) = crate::roles::persistent_warning(&agent, effort.as_deref()) {
                        warnings.push(w);
                    }
                    params.insert("action".into(), json!("set"));
                    params.insert("role".into(), json!(role.as_str()));
                    params.insert("agent".into(), json!(agent));
                    if let Some(m) = model {
                        params.insert("model".into(), json!(m));
                    }
                    if let Some(e) = effort {
                        params.insert("effort".into(), json!(e));
                    }
                }
                ProfileRolesAction::Reset { role } => {
                    params.insert("action".into(), json!("reset"));
                    params.insert("role".into(), json!(role.as_str()));
                }
            }
            for w in &warnings {
                let _ = writeln!(stderr, "warning: {w}");
            }
            let call = RpcCall {
                method: "profile.roles",
                params: Value::Object(params),
                json,
            };
            execute_rpc(&call, socket, stdout, stderr)
        }
        Ok(Command::NewWork { request, json }) => new_work(&request, json, socket, stdout, stderr),
        Ok(Command::OpenAgentTab { request, json }) => {
            open_agent_tab(&request, json, socket, stdout, stderr)
        }
        Ok(Command::StartAgent(dir)) => crate::new_work::exec(&dir),
        Ok(Command::MoveIn { yes }) => move_in(yes, stdout, stderr),
        Ok(Command::MoveBack) => move_back(stdout, stderr),
        Ok(Command::Rpc(call)) => execute_rpc(&call, socket, stdout, stderr),
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            2
        }
    }
}

/// The number of the tab, when these two variables of a tab are both there.
/// The app is not asked, so a program that outlives its tab keeps the answer.
fn tab_of(session: Option<&str>, socket: Option<&str>) -> Option<u64> {
    socket.filter(|path| !path.is_empty())?;
    session?.parse().ok()
}

fn say_inside<W: Write>(json: bool, stdout: &mut W) -> i32 {
    use crate::names::var;
    let read = |name| std::env::var(name).ok();
    let tab = tab_of(
        read(var!("SESSION_ID")).as_deref(),
        read(var!("SOCKET")).as_deref(),
    );
    let _ = match tab {
        Some(id) if json => writeln!(stdout, "{}", json!({"inside": true, "session_id": id})),
        None if json => writeln!(stdout, "{}", json!({"inside": false})),
        Some(id) => writeln!(stdout, "in {APP}: tab #{id}"),
        None => writeln!(stdout, "not in {APP}"),
    };
    i32::from(tab.is_none())
}

fn new_work<W: Write, E: Write>(
    request: &crate::new_work::Request,
    json: bool,
    socket: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    use crate::new_work::{start, Env, GROUP, VERB};
    let done = Env::current().map_err(Failed::from).and_then(|mut env| {
        env.socket = socket.to_owned();
        ask_and_say(stderr, |patience| start(request, &env, patience))
    });
    match done {
        Ok(done) if json => {
            for warning in &done.warnings {
                let _ = writeln!(stderr, "warning: {warning}");
            }
            write_pretty_fallback(&done.json(), stdout);
            0
        }
        Ok(done) => {
            for warning in &done.warnings {
                let _ = writeln!(stderr, "warning: {warning}");
            }
            let _ = write!(stdout, "{}", done.text());
            0
        }
        Err(why) => failed(&format!("{CLI} {GROUP} {VERB}"), &why, json, stdout, stderr),
    }
}

fn open_agent_tab<W: Write, E: Write>(
    request: &crate::new_work::TabOpenRequest,
    json: bool,
    socket: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    use crate::new_work::{start_in_folder, Env};
    let done = Env::current().map_err(Failed::from).and_then(|mut env| {
        env.socket = socket.to_owned();
        ask_and_say(stderr, |patience| start_in_folder(request, &env, patience))
    });
    match done {
        Ok(done) if json => {
            for warning in &done.warnings {
                let _ = writeln!(stderr, "warning: {warning}");
            }
            write_pretty_fallback(&done.json(), stdout);
            0
        }
        Ok(done) => {
            for warning in &done.warnings {
                let _ = writeln!(stderr, "warning: {warning}");
            }
            let _ = write!(stdout, "{}", done.text());
            0
        }
        Err(why) => failed(&format!("{CLI} tab open"), &why, json, stdout, stderr),
    }
}

fn parse_new_work(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    use crate::new_work::{usage, Request, EXEC, GROUP, VERB};
    let usage = || format!("Usage: {}", usage());
    let help = |arg: &str| matches!(arg, "help" | "--help" | "-h");
    match args.first().map(String::as_str) {
        None => return Err(usage()),
        Some(first) if help(first) => return Ok(Command::Help(HelpTopic::Worktree)),
        Some(EXEC) => {
            return match &args[1..] {
                [dir] => Ok(Command::StartAgent(dir.into())),
                _ => Err(format!("Usage: {CLI} {GROUP} {EXEC} <folder>")),
            }
        }
        Some(VERB) => {}
        Some(other) => return Err(format!("unknown subcommand '{other}'.\n{}", usage())),
    }
    let mut request = Request::default();
    let mut json = false;
    let mut name = None;
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg, None),
        };
        let slot = match flag {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Worktree)),
            "--bg" if inline.is_none() => {
                request.background = true;
                i += 1;
                continue;
            }
            "--writable" if inline.is_none() => {
                request.writable = true;
                i += 1;
                continue;
            }
            "--json" if inline.is_none() => {
                json = true;
                i += 1;
                continue;
            }
            "--ws" | "--workspace" => &mut request.workspace,
            "--branch" => &mut request.branch,
            "--base" => &mut request.base,
            "--role" => &mut request.role,
            "--agent" => &mut request.agent,
            "--model" => &mut request.model,
            "--effort" => &mut request.effort,
            "--session-name" => &mut request.session_name,
            "--prompt" => &mut request.prompt,
            "--prompt-file" => {
                let value = match inline {
                    Some(value) => {
                        i += 1;
                        value
                    }
                    None => take_value(args, &mut i, flag)?,
                };
                request.prompt_file = Some(value.into());
                continue;
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unknown flag '{arg}'.\n{}", usage()));
            }
            _ if name.is_none() => {
                name = Some(arg.to_owned());
                i += 1;
                continue;
            }
            _ => return Err(format!("unexpected argument '{arg}'.\n{}", usage())),
        };
        *slot = Some(match inline {
            Some(value) => {
                i += 1;
                value
            }
            None => take_value(args, &mut i, flag)?,
        });
    }
    request.name = name.ok_or_else(|| format!("missing required argument <name>.\n{}", usage()))?;
    if request.workspace.is_none() && default_ws.is_some() {
        request.workspace = default_ws.map(str::to_owned);
        request.workspace_from_env = true;
    }
    Ok(Command::NewWork { request, json })
}

/// The move of this installation, when there is an old one to move from.
fn mover(command: &str) -> Result<crate::move_in::Mover, String> {
    use crate::move_in::{Env, Mover};
    let refused = |why: &str| format!("{CLI} {command}: {why}");
    let env = Env::of_this_installation()
        .map_err(refused)?
        .ok_or_else(|| refused("there is no old installation to move from."))?;
    Mover::open(env).map_err(|error| refused(&open_refusal(&error)))
}

/// The app holds the lock, or its window or background program runs.
pub(crate) const RUNS: &str = concat!(crate::names::app!(), " is still running. Quit it first.");

/// Why the move could not be opened.
pub fn open_refusal(why: &crate::move_in::OpenError) -> String {
    use crate::move_in::OpenError;
    match why {
        OpenError::Busy { .. } => RUNS.to_owned(),
        OpenError::Failed(why) => why.clone(),
    }
}

/// Why `move-in` or `move-back` changed nothing.
pub(crate) fn refusal(why: &crate::move_in::Refusal) -> String {
    use crate::move_in::Refusal;
    let old = crate::names::OLD.app;
    match why {
        Refusal::OldNames => "there is no old installation to move from.".to_owned(),
        Refusal::RustermRuns => RUNS.to_owned(),
        Refusal::HangarRuns { tabs } if tabs.is_empty() => {
            format!("{old} is still open. Quit it first.")
        }
        Refusal::HangarRuns { tabs } => {
            format!("{old} is still running these tabs: {}.", tabs.join(", "))
        }
        Refusal::Conversations { held } => {
            let names: Vec<&str> = held.iter().map(|c| c.name.as_str()).collect();
            let mut text = format!(
                "{} Claude conversation(s) still run in the background: {}. {old} would open them a second time.\nTo use {old} again, first end them: run claude agents.",
                held.len(),
                names.join(", "),
            );
            for one in held
                .iter()
                .filter(|c| c.profile != crate::profiles::DEFAULT)
            {
                text.push_str(&format!(
                    "\n{} belongs to a profile. To see it there, run: CLAUDE_CONFIG_DIR=~/.{}/profiles/{}/claude claude agents",
                    one.name,
                    crate::names::OLD.cli,
                    one.profile,
                ));
            }
            text
        }
        Refusal::OldFile(why) => format!("the file of {old} cannot be used: {why}."),
        Refusal::NotConfirmed => "nothing was changed.".to_owned(),
        Refusal::Failed(why) => why.clone(),
    }
}

fn move_in<W: Write, E: Write>(yes: bool, stdout: &mut W, stderr: &mut E) -> i32 {
    match mover("move-in") {
        Ok(mut mover) => move_in_with(&mut mover, yes, &mut io::stdin().lock(), stdout, stderr),
        Err(why) => {
            let _ = writeln!(stderr, "{why}");
            1
        }
    }
}

/// `move-in` with an open move. `input` gives the answer to the question.
pub fn move_in_with<R: io::BufRead, W: Write, E: Write>(
    mover: &mut crate::move_in::Mover,
    yes: bool,
    input: &mut R,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    use crate::move_in::Refusal;
    let mut result = mover.move_in(yes);
    if result == Err(Refusal::NotConfirmed) {
        let _ = write!(
            stdout,
            "{APP}'s own tabs are not merged. Its file is set aside as {}, not deleted.\nMove in now? [y/N] ",
            mover.set_aside_name().display()
        );
        let _ = stdout.flush();
        let mut answer = String::new();
        if input.read_line(&mut answer).is_ok() && answer.trim().eq_ignore_ascii_case("y") {
            result = mover.move_in(true);
        }
    }
    match result {
        Ok(()) => {
            let _ = writeln!(stdout, "Open {APP} to move your tabs.");
            0
        }
        Err(why) => {
            let _ = writeln!(stderr, "{CLI} move-in: {}", refusal(&why));
            1
        }
    }
}

fn move_back<W: Write, E: Write>(stdout: &mut W, stderr: &mut E) -> i32 {
    match mover("move-back") {
        Ok(mut mover) => move_back_with(&mut mover, stdout, stderr),
        Err(why) => {
            let _ = writeln!(stderr, "{why}");
            1
        }
    }
}

/// `move-back` with an open move.
pub fn move_back_with<W: Write, E: Write>(
    mover: &mut crate::move_in::Mover,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let old = crate::names::OLD.app;
    match mover.move_back() {
        Ok(returned) => {
            let _ = writeln!(stdout, "Open {old} to get your tabs back.");
            if let Some(kept) = &returned.unmerged {
                let _ = writeln!(stdout, "{}", crate::move_in::unmerged_note(kept));
            }
            if !returned.newer.is_empty() {
                let _ = writeln!(
                    stdout,
                    "These conversations are newer than the ones {old} knows. To resume one by hand:"
                );
                for one in returned.newer {
                    let home = if one.profile == crate::profiles::DEFAULT {
                        String::new()
                    } else {
                        format!(
                            "CLAUDE_CONFIG_DIR=~/.{}/profiles/{}/claude ",
                            crate::names::OLD.cli,
                            one.profile
                        )
                    };
                    let _ = match &one.answer {
                        crate::move_in::Resume::Free { end } => {
                            writeln!(stdout, "  {}: {home}claude --resume {end}", one.name)
                        }
                        _ => writeln!(
                            stdout,
                            "  {}: where the conversation {} went on is not known",
                            one.name, one.id
                        ),
                    };
                }
            }
            0
        }
        Err(why) => {
            let _ = writeln!(stderr, "{CLI} move-back: {}", refusal(&why));
            1
        }
    }
}

/// Parses `args` (with `args[0]` as binary name) into a CLI [`Command`].
///
/// Returns `None` when `args` should fall through to GUI launch.
pub fn parse_command(
    args: &[String],
    default_workspace: Option<&str>,
) -> Option<Result<Command, String>> {
    let sub = args.get(1)?.as_str();
    let rest = &args[2..];
    let default_ws = default_workspace.map(str::trim).filter(|s| !s.is_empty());

    match sub {
        "help" | "--help" | "-h" => Some(parse_help(rest)),
        "version" | "--version" | "-V" => Some(parse_version(rest)),
        "restart" => Some(match rest {
            [] => Ok(Command::Restart),
            [help] if matches!(help.as_str(), "--help" | "-h") => {
                Ok(Command::Help(HelpTopic::Restart))
            }
            _ => Err(help_text(HelpTopic::Restart).trim_end().to_owned()),
        }),
        "inside" => Some(match rest {
            [] => Ok(Command::Inside { json: false }),
            [json] if json == "--json" => Ok(Command::Inside { json: true }),
            _ => Err(format!("Usage: {CLI} inside [--json]")),
        }),
        "move-in" => Some(match rest {
            [] => Ok(Command::MoveIn { yes: false }),
            [yes] if yes == "--yes" => Ok(Command::MoveIn { yes: true }),
            _ => Err(format!("Usage: {CLI} move-in [--yes]")),
        }),
        "update" | "upgrade" => Some(parse_update(rest)),
        "setup" => Some(
            if rest.is_empty()
                || matches!(
                    rest.first().map(String::as_str),
                    Some("help" | "--help" | "-h")
                )
                || (rest.first().map(String::as_str) == Some("permission")
                    && rest.iter().any(|a| a == "--help" || a == "-h"))
            {
                Ok(Command::Help(HelpTopic::Setup))
            } else {
                crate::setup_permission::parse(rest).map(Command::SetupPermission)
            },
        ),
        "move-back" => Some(match rest {
            [] => Ok(Command::MoveBack),
            _ => Err(format!("Usage: {CLI} move-back")),
        }),
        "pipeline" => Some(Ok(match rest.first().map(String::as_str) {
            None | Some("help" | "-h" | "--help") => Command::Help(HelpTopic::Pipeline),
            _ => Command::Pipeline(rest.to_vec()),
        })),
        "tty" => Some(match rest {
            [help] if matches!(help.as_str(), "--help" | "-h") => Ok(Command::Help(HelpTopic::Tty)),
            [sep, program, ..] if sep == "--" && !program.is_empty() => {
                Ok(Command::Tty(rest[1..].to_vec()))
            }
            _ => Err(help_text(HelpTopic::Tty).to_owned()),
        }),
        "mcp" => Some(parse_mcp(rest)),
        "ask" => Some(parse_ask(rest)),
        "ask-hook" => Some(Ok(Command::AskHook(rest.to_vec()))),
        "turn-hook" => Some(Ok(Command::TurnHook(rest.to_vec()))),
        "profile" => Some(parse_profile(rest)),
        "agent" => Some(parse_agent(rest)),
        "config" => Some(parse_config(rest)),
        "msg" => Some(parse_msg(rest, default_ws)),
        "ws" | "workspace" => Some(parse_ws(rest, default_ws)),
        "tab" => Some(parse_tab(rest, default_ws)),
        crate::new_work::GROUP => Some(parse_new_work(rest, default_ws)),
        _ => None,
    }
}

fn parse_agent(args: &[String]) -> Result<Command, String> {
    let usage =
        || format!("Usage: {CLI} agent models [--agent claude|agy|codex] [--refresh] [--json]");
    match args.first().map(String::as_str) {
        Some("help" | "--help" | "-h") if args.len() == 1 => {
            return Ok(Command::Help(HelpTopic::Agent));
        }
        Some("models") => {}
        _ => return Err(usage()),
    }
    let mut agent = None;
    let mut refresh = false;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--help" | "-h" => return Err(usage()),
            "--refresh" => {
                refresh = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--agent" => {
                let raw = take_value(args, &mut i, "--agent")?;
                let kind = crate::agent_catalog::AgentKind::parse(&raw).ok_or_else(|| {
                    format!(
                        "unknown agent {raw:?}. Supported: {}.",
                        crate::new_work::AGENTS.join(", ")
                    )
                })?;
                agent = Some(kind);
            }
            _ if arg.starts_with("--agent=") => {
                let raw = &arg["--agent=".len()..];
                let kind = crate::agent_catalog::AgentKind::parse(raw).ok_or_else(|| {
                    format!(
                        "unknown agent {raw:?}. Supported: {}.",
                        crate::new_work::AGENTS.join(", ")
                    )
                })?;
                agent = Some(kind);
                i += 1;
            }
            _ => return Err(usage()),
        }
    }
    Ok(Command::AgentModels {
        agent,
        refresh,
        json,
    })
}

fn parse_profile(args: &[String]) -> Result<Command, String> {
    if args.first().map(String::as_str) == Some("roles") {
        return parse_profile_roles(&args[1..]);
    }
    let words: Vec<_> = args
        .iter()
        .map(String::as_str)
        .filter(|v| *v != "--json")
        .collect();
    let (method, params) = match words.as_slice() {
        ["list"] => ("profile.list", json!({})),
        ["current"] => ("profile.current", json!({})),
        ["select", id] => ("profile.select", json!({"profile":id})),
        _ => {
            return Err(concat!(
                "Usage: ",
                crate::names::cli!(),
                " profile list | current | select <name-or-id> | roles [set|reset ...] [--json]"
            )
            .into())
        }
    };
    Ok(Command::Rpc(RpcCall {
        method,
        params,
        json: args.iter().any(|v| v == "--json"),
    }))
}

fn parse_profile_roles(args: &[String]) -> Result<Command, String> {
    let usage = || {
        let roles = crate::roles::names_pipe();
        format!(
            "Usage:\n  {CLI} profile roles [--profile <name-or-id>] [--json]\n  \
             {CLI} profile roles set <{roles}> --agent <claude|agy|codex> [--model <model>] [--effort <level>] [--profile <name-or-id>] [--json]\n  \
             {CLI} profile roles reset <{roles}> [--profile <name-or-id>] [--json]"
        )
    };
    let mut profile: Option<String> = None;
    let mut json = false;
    match args.first().map(String::as_str) {
        Some("set") => {
            let Some(raw_role) = args.get(1) else {
                return Err(usage());
            };
            let role = crate::roles::AgentRole::parse(raw_role)
                .ok_or_else(|| crate::roles::unknown_role_error(raw_role))?;
            let mut agent: Option<String> = None;
            let mut model: Option<String> = None;
            let mut effort: Option<String> = None;
            let mut i = 2;
            while i < args.len() {
                let arg = args[i].as_str();
                match arg {
                    "--json" => {
                        json = true;
                        i += 1;
                    }
                    "--profile" => profile = Some(take_value(args, &mut i, arg)?),
                    _ if arg.starts_with("--profile=") => {
                        profile = Some(arg["--profile=".len()..].to_owned());
                        i += 1;
                    }
                    "--agent" => agent = Some(take_value(args, &mut i, arg)?),
                    _ if arg.starts_with("--agent=") => {
                        agent = Some(arg["--agent=".len()..].to_owned());
                        i += 1;
                    }
                    "--model" => model = Some(take_value(args, &mut i, arg)?),
                    _ if arg.starts_with("--model=") => {
                        model = Some(arg["--model=".len()..].to_owned());
                        i += 1;
                    }
                    "--effort" => effort = Some(take_value(args, &mut i, arg)?),
                    _ if arg.starts_with("--effort=") => {
                        effort = Some(arg["--effort=".len()..].to_owned());
                        i += 1;
                    }
                    _ => return Err(usage()),
                }
            }
            let Some(agent) = agent else {
                return Err(format!(
                    "missing required --agent <claude|agy|codex>.\n{}",
                    usage()
                ));
            };
            Ok(Command::ProfileRoles {
                profile,
                action: ProfileRolesAction::Set {
                    role,
                    agent,
                    model,
                    effort,
                },
                json,
            })
        }
        Some("reset") => {
            let Some(raw_role) = args.get(1) else {
                return Err(usage());
            };
            let role = crate::roles::AgentRole::parse(raw_role)
                .ok_or_else(|| crate::roles::unknown_role_error(raw_role))?;
            let mut i = 2;
            while i < args.len() {
                let arg = args[i].as_str();
                match arg {
                    "--json" => {
                        json = true;
                        i += 1;
                    }
                    "--profile" => profile = Some(take_value(args, &mut i, arg)?),
                    _ if arg.starts_with("--profile=") => {
                        profile = Some(arg["--profile=".len()..].to_owned());
                        i += 1;
                    }
                    _ => return Err(usage()),
                }
            }
            Ok(Command::ProfileRoles {
                profile,
                action: ProfileRolesAction::Reset { role },
                json,
            })
        }
        _ => {
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].as_str();
                match arg {
                    "--json" => {
                        json = true;
                        i += 1;
                    }
                    "--profile" => profile = Some(take_value(args, &mut i, arg)?),
                    _ if arg.starts_with("--profile=") => {
                        profile = Some(arg["--profile=".len()..].to_owned());
                        i += 1;
                    }
                    _ => return Err(usage()),
                }
            }
            Ok(Command::ProfileRoles {
                profile,
                action: ProfileRolesAction::List,
                json,
            })
        }
    }
}

fn parse_version(args: &[String]) -> Result<Command, String> {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            other => {
                return Err(format!(
                    "unexpected argument '{other}' for '{CLI} --version'."
                ));
            }
        }
    }
    Ok(Command::Version { json })
}

fn parse_update(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Command::Help(HelpTopic::Update));
    }
    crate::update::parse(args)
        .map(Command::Update)
        .map_err(|why| format!("{why}. {}", help_text(HelpTopic::Update).trim_end()))
}

fn parse_help(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        None => Ok(Command::Help(HelpTopic::Main)),
        Some("agent") if args.len() == 1 => Ok(Command::Help(HelpTopic::Agent)),
        Some("ask") if args.len() == 1 => Ok(Command::Help(HelpTopic::Ask)),
        Some("pipeline") if args.len() == 1 => Ok(Command::Help(HelpTopic::Pipeline)),
        Some("tty") if args.len() == 1 => Ok(Command::Help(HelpTopic::Tty)),
        Some("ws" | "workspace") if args.len() == 1 => Ok(Command::Help(HelpTopic::Workspace)),
        Some("tab") if args.len() == 1 => Ok(Command::Help(HelpTopic::Tab)),
        Some("mcp") if args.len() == 1 => Ok(Command::Help(HelpTopic::Mcp)),
        Some("update") if args.len() == 1 => Ok(Command::Help(HelpTopic::Update)),
        Some("setup") if args.len() == 1 => Ok(Command::Help(HelpTopic::Setup)),
        Some(crate::new_work::GROUP) if args.len() == 1 => Ok(Command::Help(HelpTopic::Worktree)),
        Some(other) => Err(format!(
            "unknown help topic '{other}'. Run '{CLI} --help' for usage."
        )),
    }
}

fn parse_ask(args: &[String]) -> Result<Command, String> {
    let usage = || help_text(HelpTopic::Ask).trim_end().to_owned();
    let mut timeout = None;
    let mut to = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "--help" | "-h") && args.len() == 1 {
            return Ok(Command::Help(HelpTopic::Ask));
        }
        if arg == "--timeout" {
            let Some(raw) = args.get(i + 1) else {
                return Err("--timeout takes 1 to 86400 seconds".to_owned());
            };
            if timeout.is_some() {
                return Err(usage());
            }
            match raw.parse::<u64>() {
                Ok(seconds @ 1..=86_400) => {
                    timeout = Some(std::time::Duration::from_secs(seconds));
                }
                _ => return Err("--timeout takes 1 to 86400 seconds".to_owned()),
            }
            i += 2;
            continue;
        }
        if let Some(raw) = arg.strip_prefix("--timeout=") {
            if timeout.is_some() {
                return Err(usage());
            }
            match raw.parse::<u64>() {
                Ok(seconds @ 1..=86_400) => {
                    timeout = Some(std::time::Duration::from_secs(seconds));
                }
                _ => return Err("--timeout takes 1 to 86400 seconds".to_owned()),
            }
            i += 1;
            continue;
        }
        if arg == "--to" {
            let Some(raw) = args.get(i + 1) else {
                return Err("--to takes a non-empty tab target".to_owned());
            };
            let trimmed = raw.trim();
            if to.is_some() || trimmed.is_empty() {
                return Err(usage());
            }
            to = Some(trimmed.to_owned());
            i += 2;
            continue;
        }
        if let Some(raw) = arg.strip_prefix("--to=") {
            let trimmed = raw.trim();
            if to.is_some() || trimmed.is_empty() {
                return Err(usage());
            }
            to = Some(trimmed.to_owned());
            i += 1;
            continue;
        }
        return Err(usage());
    }
    Ok(Command::Ask { timeout, to })
}

fn parse_mcp(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Command::Help(HelpTopic::Mcp));
    }
    if let Some(arg) = args.first() {
        return Err(format!(
            "unexpected argument '{arg}' for '{CLI} mcp'. Run '{CLI} mcp --help' for usage."
        ));
    }
    Ok(Command::Mcp)
}

fn parse_ws(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(format!(
            "missing workspace subcommand.\n\n{}",
            help_text(HelpTopic::Workspace)
        ));
    };
    let rest = &args[1..];
    match sub {
        "help" | "--help" | "-h" => Ok(Command::Help(HelpTopic::Workspace)),
        "list" => parse_ws_list(rest),
        "create" => parse_ws_create(rest),
        "update" => parse_ws_update(rest, default_ws),
        "select" => parse_ws_select(rest),
        "pin" => parse_ws_pin(rest, false),
        "unpin" => parse_ws_pin(rest, true),
        "move" => parse_ws_move(rest),
        "sort" => parse_ws_sort(rest),
        "discover" => parse_ws_discover(rest, default_ws),
        other => Err(format!(
            "unknown workspace subcommand '{other}'.\n\n{}",
            help_text(HelpTopic::Workspace)
        )),
    }
}

fn parse_tab(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(format!(
            "missing tab subcommand.\n\n{}",
            help_text(HelpTopic::Tab)
        ));
    };
    let rest = &args[1..];
    let mut command = match sub {
        "help" | "--help" | "-h" => Ok(Command::Help(HelpTopic::Tab)),
        "list" => parse_tab_list(rest),
        "open" => parse_tab_open(rest, default_ws),
        "focus" => parse_tab_id_only(rest, "tab.focus", "focus"),
        "pin" => parse_tab_pin(rest, false),
        "unpin" => parse_tab_pin(rest, true),
        "rename" => parse_tab_rename(rest),
        "move" => parse_tab_move(rest),
        "sort" => parse_tab_sort(rest, default_ws),
        "close" => parse_tab_close(rest),
        "reopen" => parse_tab_no_args(rest, "tab.reopen", "reopen"),
        "closed" => parse_tab_no_args(rest, "tab.closed", "closed"),
        "status" => parse_tab_id_only(rest, "tab.status", "status"),
        "read" => parse_tab_read(rest),
        "send" => parse_tab_send(rest),
        "wait" => parse_tab_wait(rest, default_ws),
        "auto-nudge" => parse_tab_auto_nudge(rest, default_ws),
        other => Err(format!(
            "unknown tab subcommand '{other}'.\n\n{}",
            help_text(HelpTopic::Tab)
        )),
    }?;
    // A name is looked up in the workspace of the caller.
    if let (Command::Rpc(call), Some(ws)) = (&mut command, default_ws) {
        if let Some(params) = call.params.as_object_mut() {
            if params.contains_key("target") {
                params.insert("caller_workspace".to_owned(), ws.into());
                params.insert("caller_workspace_from_env".to_owned(), Value::Bool(true));
            }
        }
    }
    Ok(command)
}

fn parse_ws_list(args: &[String]) -> Result<Command, String> {
    let mut json_out = false;
    for arg in args {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
            "--json" => json_out = true,
            other => {
                return Err(format!(
                    "unexpected argument '{other}' for '{CLI} ws list'. Usage: {CLI} ws list [--json]"
                ));
            }
        }
    }
    Ok(Command::Rpc(RpcCall {
        method: "workspace.list",
        params: json!({}),
        json: json_out,
    }))
}

fn parse_ws_create(args: &[String]) -> Result<Command, String> {
    let mut folder: Option<String> = None;
    let mut name: Option<String> = None;
    let mut bg = false;
    let mut layout = None;
    let mut json_out = false;
    let mut end_of_flags = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !end_of_flags {
            match arg {
                "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
                "--" => {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                "--worktree-layout" => {
                    layout = Some(take_value(args, &mut i, arg)?);
                    continue;
                }
                _ if arg.starts_with("--worktree-layout=") => {
                    layout = Some(arg["--worktree-layout=".len()..].to_owned());
                    i += 1;
                    continue;
                }
                "--json" => {
                    json_out = true;
                    i += 1;
                    continue;
                }
                "--bg" => {
                    bg = true;
                    i += 1;
                    continue;
                }
                "--name" => {
                    name = Some(take_value(args, &mut i, "--name")?);
                    continue;
                }
                _ if arg.starts_with("--name=") => {
                    name = Some(arg["--name=".len()..].to_owned());
                    i += 1;
                    continue;
                }
                _ if arg.starts_with('-') => {
                    return Err(format!(
                        "unknown flag '{arg}' for '{CLI} ws create'. Usage: {CLI} ws create <folder> [--name <name>] [--worktree-layout grouped|alongside] [--bg] [--json]"
                    ));
                }
                _ => {}
            }
        }

        if folder.is_none() {
            folder = Some(arg.to_owned());
        } else {
            return Err(format!(
                "unexpected positional argument '{arg}' for '{CLI} ws create'. Usage: {CLI} ws create <folder> [--name <name>] [--worktree-layout grouped|alongside] [--bg] [--json]"
            ));
        }
        i += 1;
    }

    let folder = folder.ok_or_else(|| {
        concat!("missing required argument <folder>. Usage: ", crate::names::cli!(), " ws create <folder> [--name <name>] [--worktree-layout grouped|alongside] [--bg] [--json]").to_owned()
    })?;
    if folder.trim().is_empty() {
        return Err("<folder> cannot be empty.".to_owned());
    }

    let mut params = Map::new();
    if let Some(mode) = layout {
        crate::discover::WorktreeLayout::parse(&mode)?;
        params.insert("worktree_layout".into(), Value::String(mode));
    }
    params.insert("folder".to_owned(), Value::String(folder));
    if let Some(name) = name {
        params.insert("name".to_owned(), Value::String(name));
    }
    if bg {
        params.insert("select".to_owned(), Value::Bool(false));
    }

    Ok(Command::Rpc(RpcCall {
        method: "workspace.create",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_ws_update(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let mut workspace: Option<String> = None;
    let mut name: Option<String> = None;
    let mut folder: Option<String> = None;
    let mut auto_nudge: Option<String> = None;
    let mut layout = None;
    let mut json_out = false;
    let mut end_of_flags = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !end_of_flags {
            match arg {
                "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
                "--" => {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                "--worktree-layout" => {
                    layout = Some(take_value(args, &mut i, arg)?);
                    continue;
                }
                _ if arg.starts_with("--worktree-layout=") => {
                    layout = Some(arg["--worktree-layout=".len()..].to_owned());
                    i += 1;
                    continue;
                }
                "--json" => {
                    json_out = true;
                    i += 1;
                    continue;
                }
                "--ws" | "--workspace" => {
                    let value = take_value(args, &mut i, arg)?;
                    set_workspace_once(
                        &mut workspace,
                        value,
                        concat!(crate::names::cli!(), " ws update"),
                    )?;
                    continue;
                }
                "--name" => {
                    name = Some(take_value(args, &mut i, "--name")?);
                    continue;
                }
                "--folder" => {
                    folder = Some(take_value(args, &mut i, "--folder")?);
                    continue;
                }
                _ if arg.starts_with("--ws=") => {
                    let value = arg["--ws=".len()..].to_owned();
                    set_workspace_once(
                        &mut workspace,
                        value,
                        concat!(crate::names::cli!(), " ws update"),
                    )?;
                    i += 1;
                    continue;
                }
                _ if arg.starts_with("--workspace=") => {
                    let value = arg["--workspace=".len()..].to_owned();
                    set_workspace_once(
                        &mut workspace,
                        value,
                        concat!(crate::names::cli!(), " ws update"),
                    )?;
                    i += 1;
                    continue;
                }
                _ if arg.starts_with("--name=") => {
                    name = Some(arg["--name=".len()..].to_owned());
                    i += 1;
                    continue;
                }
                _ if arg.starts_with("--folder=") => {
                    folder = Some(arg["--folder=".len()..].to_owned());
                    i += 1;
                    continue;
                }
                "--auto-nudge" => {
                    let value = take_value(args, &mut i, arg)?;
                    auto_nudge = Some(value);
                    continue;
                }
                _ if arg.starts_with("--auto-nudge=") => {
                    auto_nudge = Some(arg["--auto-nudge=".len()..].to_owned());
                    i += 1;
                    continue;
                }
                _ if arg.starts_with('-') => {
                    return Err(format!(
                        "unknown flag '{arg}' for '{CLI} ws update'. Usage: {CLI} ws update [workspace] [--name <name>] [--worktree-layout grouped|alongside] [--folder <dir>] [--auto-nudge inherit|on|off] [--json]"
                    ));
                }
                _ => {}
            }
        }
        set_workspace_once(
            &mut workspace,
            arg.to_owned(),
            concat!(crate::names::cli!(), " ws update"),
        )?;
        i += 1;
    }

    if layout.is_none() && name.is_none() && folder.is_none() && auto_nudge.is_none() {
        return Err(
            "missing update flag: specify at least one of --name <name>, --folder <dir>, --worktree-layout grouped|alongside, or --auto-nudge <inherit|on|off>."
                .to_owned(),
        );
    }
    if let Some(ref dir) = folder {
        if dir.trim().is_empty() {
            return Err("--folder cannot be empty.".to_owned());
        }
    }

    let ws_from_env = workspace.is_none() && default_ws.is_some();
    let resolved = workspace.or_else(|| default_ws.map(str::to_owned));
    let mut params = Map::new();
    if let Some(mode) = layout {
        crate::discover::WorktreeLayout::parse(&mode)?;
        params.insert("worktree_layout".into(), Value::String(mode));
    }
    if let Some(ws) = resolved {
        params.insert("workspace".to_owned(), workspace_param(&ws));
    }
    if ws_from_env {
        params.insert("workspace_from_env".to_owned(), Value::Bool(true));
    }
    if let Some(name) = name {
        params.insert("name".to_owned(), Value::String(name));
    }
    if let Some(folder) = folder {
        params.insert("folder".to_owned(), Value::String(folder));
    }
    if let Some(mode) = auto_nudge {
        params.insert("auto_nudge".to_owned(), Value::String(mode));
    }

    Ok(Command::Rpc(RpcCall {
        method: "workspace.update",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_ws_select(args: &[String]) -> Result<Command, String> {
    let mut workspace: Option<String> = None;
    let mut json_out = false;
    let mut end_of_flags = false;

    for arg in args {
        let s = arg.as_str();
        if !end_of_flags {
            match s {
                "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
                "--" => {
                    end_of_flags = true;
                    continue;
                }
                "--json" => {
                    json_out = true;
                    continue;
                }
                _ if s.starts_with('-') => {
                    return Err(format!(
                        "unknown flag '{s}' for '{CLI} ws select'. Usage: {CLI} ws select <workspace> [--json]"
                    ));
                }
                _ => {}
            }
        }
        if workspace.is_none() {
            workspace = Some(s.to_owned());
        } else {
            return Err(format!(
                "unexpected positional argument '{s}' for '{CLI} ws select'. Usage: {CLI} ws select <workspace> [--json]"
            ));
        }
    }

    let workspace = workspace.ok_or_else(|| {
        concat!(
            "missing required argument <workspace>. Usage: ",
            crate::names::cli!(),
            " ws select <workspace> [--json]"
        )
        .to_owned()
    })?;
    if workspace.is_empty() {
        return Err("<workspace> cannot be empty.".to_owned());
    }

    Ok(Command::Rpc(RpcCall {
        method: "workspace.select",
        params: json!({ "workspace": workspace_param(&workspace) }),
        json: json_out,
    }))
}

fn parse_ws_pin(args: &[String], unpin_default: bool) -> Result<Command, String> {
    let verb = if unpin_default { "unpin" } else { "pin" };
    let usage = if unpin_default {
        concat!(crate::names::cli!(), " ws unpin <workspace> [--json]")
    } else {
        concat!(
            crate::names::cli!(),
            " ws pin <workspace> [--unpin | --toggle] [--json]"
        )
    };
    let mut workspace: Option<String> = None;
    let mut pinned: Option<bool> = Some(!unpin_default);
    let mut json_out = false;
    let mut end_of_flags = false;

    for arg in args {
        let s = arg.as_str();
        if !end_of_flags {
            match s {
                "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
                "--" => {
                    end_of_flags = true;
                    continue;
                }
                "--json" => {
                    json_out = true;
                    continue;
                }
                "--unpin" if !unpin_default => {
                    pinned = Some(false);
                    continue;
                }
                "--toggle" if !unpin_default => {
                    pinned = None;
                    continue;
                }
                _ if s.starts_with('-') => {
                    return Err(format!(
                        "unknown flag '{s}' for '{CLI} ws {verb}'. Usage: {usage}"
                    ));
                }
                _ => {}
            }
        }
        if workspace.is_some() {
            return Err(format!(
                "unexpected positional argument '{s}' for '{CLI} ws {verb}'. Usage: {usage}"
            ));
        }
        workspace = Some(s.to_owned());
    }

    let workspace = workspace
        .ok_or_else(|| format!("missing required argument <workspace>. Usage: {usage}"))?;
    if workspace.is_empty() {
        return Err("<workspace> cannot be empty.".to_owned());
    }

    let mut params = Map::new();
    params.insert("workspace".to_owned(), workspace_param(&workspace));
    if let Some(pinned) = pinned {
        params.insert("pinned".to_owned(), Value::Bool(pinned));
    }

    Ok(Command::Rpc(RpcCall {
        method: "workspace.pin",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_ws_move(args: &[String]) -> Result<Command, String> {
    const USAGE: &str = concat!(
        crate::names::cli!(),
        " ws move <workspace> (--up | --down | --to <index>) [--json]"
    );
    let mut workspace: Option<String> = None;
    let mut delta: Option<isize> = None;
    let mut target: Option<usize> = None;
    let mut json_out = false;
    let mut end_of_flags = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !end_of_flags {
            match arg {
                "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
                "--" => {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                "--json" => {
                    json_out = true;
                    i += 1;
                    continue;
                }
                "--up" => {
                    if delta.is_some() || target.is_some() {
                        return Err(format!(
                            "specify only one of --up, --down, or --to. Usage: {USAGE}"
                        ));
                    }
                    delta = Some(-1);
                    i += 1;
                    continue;
                }
                "--down" => {
                    if delta.is_some() || target.is_some() {
                        return Err(format!(
                            "specify only one of --up, --down, or --to. Usage: {USAGE}"
                        ));
                    }
                    delta = Some(1);
                    i += 1;
                    continue;
                }
                "--to" => {
                    if delta.is_some() || target.is_some() {
                        return Err(format!(
                            "specify only one of --up, --down, or --to. Usage: {USAGE}"
                        ));
                    }
                    let raw = take_value(args, &mut i, "--to")?;
                    target = Some(parse_non_negative_index(&raw, "--to")?);
                    continue;
                }
                _ if arg.starts_with("--to=") => {
                    if delta.is_some() || target.is_some() {
                        return Err(format!(
                            "specify only one of --up, --down, or --to. Usage: {USAGE}"
                        ));
                    }
                    target = Some(parse_non_negative_index(&arg["--to=".len()..], "--to")?);
                    i += 1;
                    continue;
                }
                _ if arg.starts_with('-') => {
                    return Err(format!(
                        "unknown flag '{arg}' for '{CLI} ws move'. Usage: {USAGE}"
                    ));
                }
                _ => {}
            }
        }
        if workspace.is_some() {
            return Err(format!(
                "unexpected positional argument '{arg}' for '{CLI} ws move'. Usage: {USAGE}"
            ));
        }
        workspace = Some(arg.to_owned());
        i += 1;
    }

    let workspace = workspace
        .ok_or_else(|| format!("missing required argument <workspace>. Usage: {USAGE}"))?;
    if workspace.is_empty() {
        return Err("<workspace> cannot be empty.".to_owned());
    }

    let mut params = Map::new();
    params.insert("workspace".to_owned(), workspace_param(&workspace));
    match (delta, target) {
        (Some(d), None) => {
            params.insert("delta".to_owned(), Value::from(d));
        }
        (None, Some(idx)) => {
            params.insert("index".to_owned(), Value::from(idx));
        }
        _ => {
            return Err(format!(
                "missing direction: specify one of --up, --down, or --to <index>. Usage: {USAGE}"
            ));
        }
    }

    Ok(Command::Rpc(RpcCall {
        method: "workspace.move",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_ws_sort(args: &[String]) -> Result<Command, String> {
    const USAGE: &str = concat!(
        crate::names::cli!(),
        " ws sort <manual|status|name|recent> [--json]"
    );
    let mut order: Option<SortOrder> = None;
    let mut json_out = false;

    for arg in args {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
            "--json" => json_out = true,
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag '{other}' for '{CLI} ws sort'. Usage: {USAGE}"
                ));
            }
            other => {
                if order.is_some() {
                    return Err(format!(
                        "unexpected argument '{other}' for '{CLI} ws sort'. Usage: {USAGE}"
                    ));
                }
                order = Some(parse_sort_order(other, USAGE)?);
            }
        }
    }

    let order =
        order.ok_or_else(|| format!("missing required argument <order>. Usage: {USAGE}"))?;
    Ok(Command::Rpc(RpcCall {
        method: "workspace.sort",
        params: json!({ "order": order.as_str() }),
        json: json_out,
    }))
}

fn parse_ws_discover(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let mut workspace: Option<String> = None;
    let mut json_out = false;
    let mut end_of_flags = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !end_of_flags {
            match arg {
                "--help" | "-h" => return Ok(Command::Help(HelpTopic::Workspace)),
                "--" => {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                "--json" => {
                    json_out = true;
                    i += 1;
                    continue;
                }
                "--ws" | "--workspace" => {
                    let value = take_value(args, &mut i, arg)?;
                    set_workspace_once(
                        &mut workspace,
                        value,
                        concat!(crate::names::cli!(), " ws discover"),
                    )?;
                    continue;
                }
                _ if arg.starts_with("--ws=") => {
                    let value = arg["--ws=".len()..].to_owned();
                    set_workspace_once(
                        &mut workspace,
                        value,
                        concat!(crate::names::cli!(), " ws discover"),
                    )?;
                    i += 1;
                    continue;
                }
                _ if arg.starts_with("--workspace=") => {
                    let value = arg["--workspace=".len()..].to_owned();
                    set_workspace_once(
                        &mut workspace,
                        value,
                        concat!(crate::names::cli!(), " ws discover"),
                    )?;
                    i += 1;
                    continue;
                }
                _ if arg.starts_with('-') => {
                    return Err(format!(
                        "unknown flag '{arg}' for '{CLI} ws discover'. Usage: {CLI} ws discover [workspace] [--json]"
                    ));
                }
                _ => {}
            }
        }
        set_workspace_once(
            &mut workspace,
            arg.to_owned(),
            concat!(crate::names::cli!(), " ws discover"),
        )?;
        i += 1;
    }

    let ws_from_env = workspace.is_none() && default_ws.is_some();
    let resolved = workspace.or_else(|| default_ws.map(str::to_owned));
    let mut params = Map::new();
    if let Some(ws) = resolved {
        params.insert("workspace".to_owned(), workspace_param(&ws));
    }
    if ws_from_env {
        params.insert("workspace_from_env".to_owned(), Value::Bool(true));
    }

    Ok(Command::Rpc(RpcCall {
        method: "workspace.discover",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_list(args: &[String]) -> Result<Command, String> {
    let mut workspace: Option<String> = None;
    let mut json_out = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--ws" | "--workspace" => {
                let value = take_value(args, &mut i, arg)?;
                if value.is_empty() {
                    return Err(format!("{arg} cannot be empty."));
                }
                workspace = Some(value);
            }
            _ if arg.starts_with("--ws=") => {
                let value = arg["--ws=".len()..].to_owned();
                if value.is_empty() {
                    return Err("--ws cannot be empty.".to_owned());
                }
                workspace = Some(value);
                i += 1;
            }
            _ if arg.starts_with("--workspace=") => {
                let value = arg["--workspace=".len()..].to_owned();
                if value.is_empty() {
                    return Err("--workspace cannot be empty.".to_owned());
                }
                workspace = Some(value);
                i += 1;
            }
            other => {
                return Err(format!(
                    "unexpected argument '{other}' for '{CLI} tab list'. Usage: {CLI} tab list [--ws <ws>] [--json]"
                ));
            }
        }
    }

    let mut params = Map::new();
    if let Some(ws) = workspace {
        params.insert("workspace".to_owned(), workspace_param(&ws));
    }

    Ok(Command::Rpc(RpcCall {
        method: "tab.list",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_open(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let mut workspace: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut worktree: Option<String> = None;
    let mut auth_source = None;
    let mut branch: Option<String> = None;
    let mut base: Option<String> = None;
    let mut cmd: Option<String> = None;
    let mut name: Option<String> = None;
    let mut role: Option<String> = None;
    let mut writable = false;
    let mut agent: Option<String> = None;
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut prompt: Option<String> = None;
    let mut prompt_file: Option<PathBuf> = None;
    let mut reuse = false;
    let mut bg = false;
    let mut json_out = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--reuse" => {
                reuse = true;
                i += 1;
            }
            "--bg" => {
                bg = true;
                i += 1;
            }
            "--ws" | "--workspace" => {
                let value = take_value(args, &mut i, arg)?;
                if value.is_empty() {
                    return Err(format!("{arg} cannot be empty."));
                }
                workspace = Some(value);
            }
            "--cwd" => {
                cwd = Some(take_value(args, &mut i, "--cwd")?);
            }
            "--auth-source" => {
                auth_source = Some(take_value(args, &mut i, arg)?);
            }
            _ if arg.starts_with("--auth-source=") => {
                auth_source = Some(arg["--auth-source=".len()..].into());
                i += 1;
            }
            "--worktree" => {
                worktree = Some(take_value(args, &mut i, "--worktree")?);
            }
            "--branch" => {
                branch = Some(take_value(args, &mut i, "--branch")?);
            }
            "--base" => {
                base = Some(take_value(args, &mut i, "--base")?);
            }
            "--cmd" => {
                cmd = Some(take_value(args, &mut i, "--cmd")?);
            }
            "--role" => {
                role = Some(take_value(args, &mut i, "--role")?);
            }
            "--writable" => {
                writable = true;
                i += 1;
            }
            "--agent" => {
                agent = Some(take_value(args, &mut i, "--agent")?);
            }
            "--model" => {
                model = Some(take_value(args, &mut i, "--model")?);
            }
            "--effort" => {
                effort = Some(take_value(args, &mut i, "--effort")?);
            }
            "--prompt" => {
                prompt = Some(take_value(args, &mut i, "--prompt")?);
            }
            "--prompt-file" => {
                prompt_file = Some(take_value(args, &mut i, "--prompt-file")?.into());
            }
            _ if arg.starts_with("--ws=") => {
                let value = arg["--ws=".len()..].to_owned();
                if value.is_empty() {
                    return Err("--ws cannot be empty.".to_owned());
                }
                workspace = Some(value);
                i += 1;
            }
            _ if arg.starts_with("--workspace=") => {
                let value = arg["--workspace=".len()..].to_owned();
                if value.is_empty() {
                    return Err("--workspace cannot be empty.".to_owned());
                }
                workspace = Some(value);
                i += 1;
            }
            _ if arg.starts_with("--cwd=") => {
                cwd = Some(arg["--cwd=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--worktree=") => {
                worktree = Some(arg["--worktree=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--branch=") => {
                branch = Some(arg["--branch=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--base=") => {
                base = Some(arg["--base=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--cmd=") => {
                cmd = Some(arg["--cmd=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--role=") => {
                role = Some(arg["--role=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--agent=") => {
                agent = Some(arg["--agent=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--model=") => {
                model = Some(arg["--model=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--effort=") => {
                effort = Some(arg["--effort=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--prompt=") => {
                prompt = Some(arg["--prompt=".len()..].to_owned());
                i += 1;
            }
            _ if arg.starts_with("--prompt-file=") => {
                prompt_file = Some(arg["--prompt-file=".len()..].into());
                i += 1;
            }
            "--session-name" => name = Some(take_value(args, &mut i, arg)?),
            _ if arg.starts_with("--session-name=") => {
                name = Some(arg["--session-name=".len()..].to_owned());
                i += 1;
            }
            other => {
                return Err(format!(
                    "unexpected argument '{other}' for '{CLI} tab open'. Usage: {CLI} tab open [--ws <ws>] [--cwd <dir>] [--auth-source oauth|api_key] [--role {}] [--writable] [--agent claude|agy|codex] [--model <model>] [--effort <level>] [--prompt <text> | --prompt-file <file>] [--worktree <name>] [--branch <br>] [--base <ref>] [--cmd <cmd>] [--session-name <name>] [--reuse] [--bg] [--json]",
                    crate::roles::names_pipe()
                ));
            }
        }
    }

    let ws_from_env = workspace.is_none() && default_ws.is_some();
    let resolved_ws = workspace.or_else(|| default_ws.map(str::to_owned));
    if agent.is_some() || role.is_some() {
        if cmd.is_some() {
            return Err("--cmd cannot be combined with --agent or --role.".into());
        }
        if reuse {
            return Err("--reuse cannot be combined with --agent or --role.".into());
        }
        if worktree.is_some() {
            return Err("--worktree cannot be combined with --agent or --role.".into());
        }
        if branch.is_some() {
            return Err("--branch cannot be combined with --agent or --role.".into());
        }
        if base.is_some() {
            return Err("--base cannot be combined with --agent or --role.".into());
        }
        let cwd = cwd
            .filter(|dir| !dir.trim().is_empty())
            .ok_or_else(|| "missing required --cwd <dir> for --agent or --role.".to_owned())?;
        return Ok(Command::OpenAgentTab {
            request: crate::new_work::TabOpenRequest {
                cwd,
                role,
                writable,
                agent,
                workspace: resolved_ws.map(|ws| workspace_param(&ws)),
                workspace_from_env: ws_from_env,
                auth_source,
                model,
                effort,
                session_name: name,
                prompt,
                prompt_file,
                focus: bg.then_some(false),
            },
            json: json_out,
        });
    }
    if model.is_some() || effort.is_some() || prompt.is_some() || prompt_file.is_some() || writable
    {
        if writable {
            return Err("--writable can only be used with --role reviewer.".into());
        }
        return Err(
            "--model, --effort, --prompt and --prompt-file require --agent or --role.".into(),
        );
    }

    let mut params = Map::new();
    if let Some(ws) = resolved_ws {
        params.insert("workspace".to_owned(), workspace_param(&ws));
    }
    if ws_from_env {
        params.insert("workspace_from_env".to_owned(), Value::Bool(true));
    }
    if let Some(cwd) = cwd {
        params.insert("cwd".to_owned(), Value::String(cwd));
    }
    if let Some(source) = auth_source {
        if !matches!(source.as_str(), "native" | "oauth" | "api_key") {
            return Err("Use native, oauth or api_key".into());
        }
        params.insert("auth_source".into(), Value::String(source));
    }
    if let Some(worktree) = worktree {
        params.insert("worktree".to_owned(), Value::String(worktree));
    }
    if let Some(branch) = branch {
        params.insert("branch".to_owned(), Value::String(branch));
    }
    if let Some(base) = base {
        params.insert("base".to_owned(), Value::String(base));
    }
    if let Some(cmd) = cmd {
        params.insert("cmd".to_owned(), Value::String(cmd));
    }
    if let Some(name) = name {
        params.insert("session_name".to_owned(), Value::String(name));
    }
    if bg {
        params.insert("focus".to_owned(), Value::Bool(false));
    }
    if reuse {
        params.insert("reuse_existing".to_owned(), Value::Bool(true));
    }

    Ok(Command::Rpc(RpcCall {
        method: "tab.open",
        params: Value::Object(params),
        json: json_out,
    }))
}

/// `tab rename <tab> <name>`. The word after the tab is the name, whatever it
/// looks like.
/// The arguments of a `tab` command without its first `--`, and from which one
/// on each is a word, also when it starts with `-`.
fn after_dashes(args: &[String]) -> (Vec<String>, usize) {
    let mut kept = args.to_vec();
    let words = kept.iter().position(|arg| arg == "--");
    if let Some(at) = words {
        kept.remove(at);
    }
    let words = words.unwrap_or(kept.len());
    (kept, words)
}

/// `arg` where it can be a flag, else what no flag matches.
fn flag(arg: &str, at: usize, words: usize) -> &str {
    if at < words {
        arg
    } else {
        ""
    }
}

fn parse_tab_rename(args: &[String]) -> Result<Command, String> {
    let usage = || {
        concat!(
            "Usage: ",
            crate::names::cli!(),
            " tab rename <tab> <name> [--json]"
        )
        .to_owned()
    };
    let mut tab = None;
    let mut name = None;
    let mut json_out = false;
    let (args, words) = after_dashes(args);
    for (i, arg) in args.iter().enumerate() {
        match flag(arg, i, words) {
            "--json" => json_out = true,
            "" if arg == "--json" && name.is_some() => json_out = true,
            "--help" | "-h" if tab.is_none() => return Ok(Command::Help(HelpTopic::Tab)),
            _ if tab.is_none() => tab = Some(parse_session_id(arg, "rename")?),
            _ if name.is_none() => name = Some(arg.clone()),
            _ => return Err(usage()),
        }
    }
    let (Some((key, id)), Some(name)) = (tab, name) else {
        return Err(usage());
    };
    let mut params = Map::new();
    params.insert(key.to_owned(), id);
    params.insert("session_name".to_owned(), Value::String(name));
    Ok(Command::Rpc(RpcCall {
        method: "tab.rename",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_id_only(args: &[String], method: &'static str, verb: &str) -> Result<Command, String> {
    let mut session_id: Option<(&str, Value)> = None;
    let mut json_out = false;

    let (args, words) = after_dashes(args);
    for (i, arg) in args.iter().enumerate() {
        match flag(arg, i, words) {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => json_out = true,
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag '{other}' for '{CLI} tab {verb}'. Usage: {CLI} tab {verb} <id> [--json]"
                ));
            }
            _ => {
                if session_id.is_some() {
                    return Err(format!(
                        "unexpected argument '{arg}' for '{CLI} tab {verb}'. Usage: {CLI} tab {verb} <id> [--json]"
                    ));
                }
                session_id = Some(parse_session_id(arg, verb)?);
            }
        }
    }

    let session_id = session_id.ok_or_else(|| {
        format!("missing required argument <id>. Usage: {CLI} tab {verb} <id> [--json]")
    })?;

    Ok(Command::Rpc(RpcCall {
        method,
        params: json!({ (session_id.0): session_id.1 }),
        json: json_out,
    }))
}

fn parse_tab_close(args: &[String]) -> Result<Command, String> {
    const USAGE: &str = concat!(crate::names::cli!(), " tab close <id> [--force] [--json]");
    let mut session_id: Option<(&str, Value)> = None;
    let mut force = false;
    let mut json_out = false;

    let (args, words) = after_dashes(args);
    for (i, arg) in args.iter().enumerate() {
        match flag(arg, i, words) {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => json_out = true,
            "--force" => force = true,
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag '{other}' for '{CLI} tab close'. Usage: {USAGE}"
                ));
            }
            _ => {
                if session_id.is_some() {
                    return Err(format!(
                        "unexpected argument '{arg}' for '{CLI} tab close'. Usage: {USAGE}"
                    ));
                }
                session_id = Some(parse_session_id(arg, "close")?);
            }
        }
    }

    let session_id =
        session_id.ok_or_else(|| format!("missing required argument <id>. Usage: {USAGE}"))?;
    let mut params = Map::new();
    params.insert(session_id.0.to_owned(), session_id.1);
    if force {
        params.insert("force".to_owned(), Value::Bool(true));
    }

    Ok(Command::Rpc(RpcCall {
        method: "tab.close",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_no_args(args: &[String], method: &'static str, verb: &str) -> Result<Command, String> {
    let mut json_out = false;
    for arg in args {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => json_out = true,
            other => {
                return Err(format!(
                    "unexpected argument '{other}' for '{CLI} tab {verb}'. Usage: {CLI} tab {verb} [--json]"
                ));
            }
        }
    }
    Ok(Command::Rpc(RpcCall {
        method,
        params: json!({}),
        json: json_out,
    }))
}

fn parse_tab_pin(args: &[String], unpin_default: bool) -> Result<Command, String> {
    let verb = if unpin_default { "unpin" } else { "pin" };
    let mut session_id: Option<(&str, Value)> = None;
    let mut pinned: Option<bool> = Some(!unpin_default);
    let mut json_out = false;

    let (args, words) = after_dashes(args);
    for (i, arg) in args.iter().enumerate() {
        match flag(arg, i, words) {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => json_out = true,
            "--unpin" if !unpin_default => pinned = Some(false),
            "--toggle" if !unpin_default => pinned = None,
            other if other.starts_with('-') => {
                let usage = if unpin_default {
                    concat!(crate::names::cli!(), " tab unpin <id> [--json]")
                } else {
                    concat!(
                        crate::names::cli!(),
                        " tab pin <id> [--unpin | --toggle] [--json]"
                    )
                };
                return Err(format!(
                    "unknown flag '{other}' for '{CLI} tab {verb}'. Usage: {usage}"
                ));
            }
            _ => {
                if session_id.is_some() {
                    let usage = if unpin_default {
                        concat!(crate::names::cli!(), " tab unpin <id> [--json]")
                    } else {
                        concat!(
                            crate::names::cli!(),
                            " tab pin <id> [--unpin | --toggle] [--json]"
                        )
                    };
                    return Err(format!(
                        "unexpected argument '{arg}' for '{CLI} tab {verb}'. Usage: {usage}"
                    ));
                }
                session_id = Some(parse_session_id(arg, verb)?);
            }
        }
    }

    let session_id = session_id.ok_or_else(|| {
        if unpin_default {
            concat!(
                "missing required argument <id>. Usage: ",
                crate::names::cli!(),
                " tab unpin <id> [--json]"
            )
            .to_owned()
        } else {
            concat!(
                "missing required argument <id>. Usage: ",
                crate::names::cli!(),
                " tab pin <id> [--unpin | --toggle] [--json]"
            )
            .to_owned()
        }
    })?;

    let mut params = Map::new();
    params.insert(session_id.0.to_owned(), session_id.1);
    if let Some(pinned) = pinned {
        params.insert("pinned".to_owned(), Value::Bool(pinned));
    }

    Ok(Command::Rpc(RpcCall {
        method: "tab.pin",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_move(args: &[String]) -> Result<Command, String> {
    const USAGE: &str = concat!(
        crate::names::cli!(),
        " tab move <id> (--left | --right | --to <index>) [--json]"
    );
    let mut session_id: Option<(&str, Value)> = None;
    let mut delta: Option<isize> = None;
    let mut target: Option<usize> = None;
    let mut json_out = false;
    let mut i = 0;
    let (args, words) = after_dashes(args);

    while i < args.len() {
        let arg = args[i].as_str();
        match flag(arg, i, words) {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--left" => {
                if delta.is_some() || target.is_some() {
                    return Err(format!(
                        "specify only one of --left, --right, or --to. Usage: {USAGE}"
                    ));
                }
                delta = Some(-1);
                i += 1;
            }
            "--right" => {
                if delta.is_some() || target.is_some() {
                    return Err(format!(
                        "specify only one of --left, --right, or --to. Usage: {USAGE}"
                    ));
                }
                delta = Some(1);
                i += 1;
            }
            "--to" => {
                if delta.is_some() || target.is_some() {
                    return Err(format!(
                        "specify only one of --left, --right, or --to. Usage: {USAGE}"
                    ));
                }
                let raw = take_value(&args, &mut i, "--to")?;
                target = Some(parse_non_negative_index(&raw, "--to")?);
            }
            _ if flag(arg, i, words).starts_with("--to=") => {
                if delta.is_some() || target.is_some() {
                    return Err(format!(
                        "specify only one of --left, --right, or --to. Usage: {USAGE}"
                    ));
                }
                target = Some(parse_non_negative_index(&arg["--to=".len()..], "--to")?);
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag '{other}' for '{CLI} tab move'. Usage: {USAGE}"
                ));
            }
            _ => {
                if session_id.is_some() {
                    return Err(format!(
                        "unexpected argument '{arg}' for '{CLI} tab move'. Usage: {USAGE}"
                    ));
                }
                session_id = Some(parse_session_id(arg, "move")?);
                i += 1;
            }
        }
    }

    let session_id =
        session_id.ok_or_else(|| format!("missing required argument <id>. Usage: {USAGE}"))?;
    let mut params = Map::new();
    params.insert(session_id.0.to_owned(), session_id.1);
    match (delta, target) {
        (Some(d), None) => {
            params.insert("delta".to_owned(), Value::from(d));
        }
        (None, Some(idx)) => {
            params.insert("index".to_owned(), Value::from(idx));
        }
        _ => {
            return Err(format!(
                "missing direction: specify one of --left, --right, or --to <index>. Usage: {USAGE}"
            ));
        }
    }

    Ok(Command::Rpc(RpcCall {
        method: "tab.move",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_sort(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    const USAGE: &str = concat!(
        crate::names::cli!(),
        " tab sort [--ws <ws>] <manual|status|name|recent> [--json]"
    );
    let mut workspace: Option<String> = None;
    let mut order: Option<SortOrder> = None;
    let mut json_out = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--ws" | "--workspace" => {
                let value = take_value(args, &mut i, arg)?;
                set_workspace_once(
                    &mut workspace,
                    value,
                    concat!(crate::names::cli!(), " tab sort"),
                )?;
            }
            _ if arg.starts_with("--ws=") => {
                let value = arg["--ws=".len()..].to_owned();
                set_workspace_once(
                    &mut workspace,
                    value,
                    concat!(crate::names::cli!(), " tab sort"),
                )?;
                i += 1;
            }
            _ if arg.starts_with("--workspace=") => {
                let value = arg["--workspace=".len()..].to_owned();
                set_workspace_once(
                    &mut workspace,
                    value,
                    concat!(crate::names::cli!(), " tab sort"),
                )?;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag '{other}' for '{CLI} tab sort'. Usage: {USAGE}"
                ));
            }
            other => {
                if order.is_some() {
                    return Err(format!(
                        "unexpected argument '{other}' for '{CLI} tab sort'. Usage: {USAGE}"
                    ));
                }
                order = Some(parse_sort_order(other, USAGE)?);
                i += 1;
            }
        }
    }

    let order =
        order.ok_or_else(|| format!("missing required argument <order>. Usage: {USAGE}"))?;
    let ws_from_env = workspace.is_none() && default_ws.is_some();
    let resolved_ws = workspace.or_else(|| default_ws.map(str::to_owned));
    let mut params = Map::new();
    if let Some(ws) = resolved_ws {
        params.insert("workspace".to_owned(), workspace_param(&ws));
    }
    if ws_from_env {
        params.insert("workspace_from_env".to_owned(), Value::Bool(true));
    }
    params.insert("order".to_owned(), Value::String(order.as_str().to_owned()));

    Ok(Command::Rpc(RpcCall {
        method: "tab.sort",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_read(args: &[String]) -> Result<Command, String> {
    let mut session_id: Option<(&str, Value)> = None;
    let mut lines: Option<usize> = None;
    let mut json_out = false;
    let mut i = 0;
    let (args, words) = after_dashes(args);

    while i < args.len() {
        let arg = args[i].as_str();
        match flag(arg, i, words) {
            "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--lines" | "-n" => {
                let raw = take_value(&args, &mut i, arg)?;
                lines = Some(parse_lines(&raw)?);
            }
            _ if flag(arg, i, words).starts_with("--lines=") => {
                lines = Some(parse_lines(&arg["--lines=".len()..])?);
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag '{other}' for '{CLI} tab read'. Usage: {CLI} tab read <id> [--lines <n>] [--json]"
                ));
            }
            _ => {
                if session_id.is_some() {
                    return Err(format!(
                        "unexpected argument '{arg}' for '{CLI} tab read'. Usage: {CLI} tab read <id> [--lines <n>] [--json]"
                    ));
                }
                session_id = Some(parse_session_id(arg, "read")?);
                i += 1;
            }
        }
    }

    let session_id = session_id.ok_or_else(|| {
        concat!(
            "missing required argument <id>. Usage: ",
            crate::names::cli!(),
            " tab read <id> [--lines <n>] [--json]"
        )
        .to_owned()
    })?;

    let mut params = Map::new();
    params.insert(session_id.0.to_owned(), session_id.1);
    if let Some(lines) = lines {
        params.insert("lines".to_owned(), Value::from(lines));
    }

    Ok(Command::Rpc(RpcCall {
        method: "tab.read",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_send(args: &[String]) -> Result<Command, String> {
    let mut session_id: Option<(&str, Value)> = None;
    let mut text: Option<String> = None;
    let mut no_enter = false;
    let mut paste = false;
    let mut json_out = false;
    let mut end_of_flags = false;

    for arg in args {
        let s = arg.as_str();
        if !end_of_flags {
            match s {
                "--help" | "-h" => return Ok(Command::Help(HelpTopic::Tab)),
                "--" => {
                    end_of_flags = true;
                    continue;
                }
                "--json" => {
                    json_out = true;
                    continue;
                }
                "--no-enter" => {
                    no_enter = true;
                    continue;
                }
                "--paste" => {
                    paste = true;
                    continue;
                }
                other if other.starts_with('-') => {
                    return Err(format!(
                        "unknown flag '{other}' for '{CLI} tab send'. Usage: {CLI} tab send <id> <text> [--no-enter] [--paste] [--json]"
                    ));
                }
                _ => {}
            }
        }

        if session_id.is_none() {
            session_id = Some(parse_session_id(s, "send")?);
        } else if text.is_none() {
            text = Some(s.to_owned());
        } else {
            return Err(format!(
                "unexpected positional argument '{s}' for '{CLI} tab send'. Usage: {CLI} tab send <id> <text> [--no-enter] [--paste] [--json]"
            ));
        }
    }

    let session_id = session_id.ok_or_else(|| {
        concat!(
            "missing required argument <id>. Usage: ",
            crate::names::cli!(),
            " tab send <id> <text> [--no-enter] [--paste] [--json]"
        )
        .to_owned()
    })?;
    let text = text.ok_or_else(|| {
        concat!(
            "missing required argument <text>. Usage: ",
            crate::names::cli!(),
            " tab send <id> <text> [--no-enter] [--paste] [--json]"
        )
        .to_owned()
    })?;

    let mut params = Map::new();
    params.insert(session_id.0.to_owned(), session_id.1);
    params.insert("text".to_owned(), Value::String(text));
    if no_enter {
        params.insert("enter".to_owned(), Value::Bool(false));
    }
    if paste {
        params.insert("paste".to_owned(), Value::Bool(true));
    }

    Ok(Command::Rpc(RpcCall {
        method: "tab.send",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    let next = *index + 1;
    let Some(value) = args.get(next) else {
        return Err(format!("flag '{flag}' requires a value."));
    };
    *index += 2;
    Ok(value.clone())
}

fn set_workspace_once(
    slot: &mut Option<String>,
    value: String,
    command: &str,
) -> Result<(), String> {
    if value.is_empty() {
        return Err("workspace cannot be empty.".to_owned());
    }
    if slot.is_some() {
        return Err(format!(
            "unexpected extra workspace argument '{value}' for '{command}'."
        ));
    }
    *slot = Some(value);
    Ok(())
}

/// The parameter that names a tab: its number, its id, or else its name.
fn parse_session_id(raw: &str, verb: &str) -> Result<(&'static str, Value), String> {
    if let Some(id) = tab_value(raw) {
        return Ok(("session_id", id));
    }
    let name = raw.trim();
    if name.is_empty() || name.parse::<f64>().is_ok() {
        return Err(format!(
            "invalid session id '{raw}' for '{CLI} tab {verb}': expected a positive integer, a tab id or the name of a tab."
        ));
    }
    Ok(("target", name.into()))
}

/// A tab `<id>` as the control plane takes it: a number or a tab id.
fn tab_value(raw: &str) -> Option<Value> {
    Some(match TabRef::parse(raw)? {
        TabRef::Number(number) => Value::from(number),
        TabRef::Id(id) => Value::from(id),
    })
}

fn parse_lines(raw: &str) -> Result<usize, String> {
    let value = raw
        .parse::<usize>()
        .map_err(|_| format!("invalid --lines value '{raw}': expected a positive integer."))?;
    if value == 0 {
        return Err("invalid --lines value '0': must be at least 1.".to_owned());
    }
    Ok(value)
}

fn parse_non_negative_index(raw: &str, flag: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .map_err(|_| format!("invalid {flag} value '{raw}': expected a non-negative integer."))
}

fn parse_sort_order(raw: &str, usage: &str) -> Result<SortOrder, String> {
    SortOrder::parse(raw).ok_or_else(|| {
        format!(
            "invalid sort order '{raw}': expected one of manual, status, name, recent. Usage: {usage}"
        )
    })
}

/// Encodes a CLI workspace selector as a JSON number if it is a non-negative
/// decimal index, or a JSON string otherwise.
pub fn workspace_param(raw: &str) -> Value {
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(index) = raw.parse::<usize>() {
            return Value::from(index);
        }
    }
    Value::String(raw.to_owned())
}

fn parse_config(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(concat!(
            "Usage: ",
            crate::names::cli!(),
            " config auto-nudge [on|off] [--json]"
        )
        .to_owned());
    };
    if sub != "auto-nudge" {
        return Err(format!(
            "unknown config key '{sub}'. Usage: {CLI} config auto-nudge [on|off] [--json]"
        ));
    }
    let mut enabled: Option<String> = None;
    let mut json_out = false;
    for arg in &args[1..] {
        match arg.as_str() {
            "--json" => json_out = true,
            "on" | "off" => enabled = Some(arg.clone()),
            other => {
                return Err(format!(
                    "unexpected argument '{other}' for '{CLI} config auto-nudge'. Expected 'on' or 'off'."
                ));
            }
        }
    }
    let mut params = Map::new();
    if let Some(val) = enabled {
        params.insert("enabled".to_owned(), Value::String(val));
    }
    Ok(Command::Rpc(RpcCall {
        method: "config.auto_nudge",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_auto_nudge(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let mut pos = Vec::new();
    let mut json_out = false;
    let (args, words) = after_dashes(args);
    for (i, arg) in args.iter().enumerate() {
        if flag(arg, i, words) == "--json" {
            json_out = true;
        } else {
            pos.push(arg.clone());
        }
    }
    if pos.len() != 2 {
        return Err(concat!(
            "Usage: ",
            crate::names::cli!(),
            " tab auto-nudge <target> <inherit|on|off> [--json]"
        )
        .to_owned());
    }
    let mut params = Map::new();
    params.insert("target".to_owned(), Value::String(pos[0].clone()));
    params.insert("mode".to_owned(), Value::String(pos[1].clone()));
    if let Some(ws) = default_ws {
        params.insert("caller_workspace".to_owned(), Value::String(ws.to_owned()));
        params.insert("caller_workspace_from_env".to_owned(), Value::Bool(true));
    }
    Ok(Command::Rpc(RpcCall {
        method: "tab.auto_nudge",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_tab_wait(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let mut target: Option<String> = None;
    let mut json_out = false;
    let mut i = 0;
    let (args, words) = after_dashes(args);
    while i < args.len() {
        match flag(&args[i], i, words) {
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--states" | "--timeout" => {
                let flag = args[i].as_str();
                let _ = take_value(&args, &mut i, flag)?;
            }
            other if !other.starts_with('-') => {
                if target.is_some() {
                    return Err(format!(
                        "unexpected argument '{}' for '{CLI} tab wait'.",
                        args[i]
                    ));
                }
                target = Some(args[i].clone());
                i += 1;
            }
            other => {
                return Err(format!("unknown flag '{other}' for '{CLI} tab wait'."));
            }
        }
    }
    let target = target.ok_or_else(|| {
        concat!(
            "Usage: ",
            crate::names::cli!(),
            " tab wait <target> [--json]"
        )
        .to_owned()
    })?;
    let mut params = Map::new();
    params.insert("target".to_owned(), Value::String(target));
    if let Some(ws) = default_ws {
        params.insert("caller_workspace".to_owned(), Value::String(ws.to_owned()));
        params.insert("caller_workspace_from_env".to_owned(), Value::Bool(true));
    }
    Ok(Command::Rpc(RpcCall {
        method: "tab.wait",
        params: Value::Object(params),
        json: json_out,
    }))
}

fn parse_msg(args: &[String], default_ws: Option<&str>) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(concat!(
            "Usage: ",
            crate::names::cli!(),
            " msg <send|history|queue|next|withdraw> ..."
        )
        .to_owned());
    };
    let rest = &args[1..];
    match sub {
        "send" => {
            let mut pos = Vec::new();
            let mut json_out = false;
            let mut when_idle = false;
            let mut end_of_flags = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    "--when-idle" => when_idle = true,
                    // Before a name that reads as a flag.
                    "--" if pos.is_empty() && !end_of_flags => end_of_flags = true,
                    _ => pos.push(arg.clone()),
                }
            }
            if pos.len() < 2 {
                return Err(concat!(
                    "Usage: ",
                    crate::names::cli!(),
                    " msg send <to> <message> [--when-idle] [--json]"
                )
                .to_owned());
            }
            let mut params = Map::new();
            params.insert("to".to_owned(), Value::String(pos[0].clone()));
            params.insert("message".to_owned(), Value::String(pos[1..].join(" ")));
            if when_idle {
                params.insert(
                    "deliver_when".to_owned(),
                    Value::String("when_idle".to_owned()),
                );
            }
            if let Some(ws) = default_ws {
                params.insert("caller_workspace".to_owned(), Value::String(ws.to_owned()));
                params.insert("caller_workspace_from_env".to_owned(), Value::Bool(true));
            }
            if let Ok(sid) = std::env::var(crate::names::var!("SESSION_ID")) {
                let owned = crate::is_tab_owner(&socket_path(), crate::names::var!("TAB_SOCKET"));
                if let (true, Ok(id)) = (owned, sid.parse::<u64>()) {
                    params.insert("from_session_id".to_owned(), Value::from(id));
                }
            }
            Ok(Command::Rpc(RpcCall {
                method: "msg.send",
                params: Value::Object(params),
                json: json_out,
            }))
        }
        "history" => {
            let mut ws: Option<String> = None;
            let mut session_id: Option<Value> = None;
            let mut limit: Option<u64> = None;
            let mut json_out = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {
                        json_out = true;
                        i += 1;
                    }
                    "--ws" | "--workspace" => {
                        let flag = rest[i].as_str();
                        ws = Some(take_value(rest, &mut i, flag)?);
                    }
                    "--session" => {
                        let raw = take_value(rest, &mut i, "--session")?;
                        session_id = Some(
                            tab_value(&raw).ok_or_else(|| format!("invalid --session '{raw}'"))?,
                        );
                    }
                    "--limit" => {
                        let raw = take_value(rest, &mut i, "--limit")?;
                        limit = Some(
                            raw.parse::<u64>()
                                .map_err(|_| format!("invalid --limit '{raw}'"))?,
                        );
                    }
                    other => {
                        return Err(format!("unknown flag '{other}' for '{CLI} msg history'."));
                    }
                }
            }
            let mut params = Map::new();
            if let Some(w) = ws {
                params.insert("workspace".to_owned(), Value::String(w));
            }
            if let Some(id) = session_id {
                params.insert("session_id".to_owned(), id);
            }
            if let Some(lim) = limit {
                params.insert("limit".to_owned(), Value::from(lim));
            }
            Ok(Command::Rpc(RpcCall {
                method: "msg.history",
                params: Value::Object(params),
                json: json_out,
            }))
        }
        "queue" => {
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => {
                        return Err(format!("unknown flag '{other}' for '{CLI} msg queue'."));
                    }
                }
            }
            let mut params = Map::new();
            if let Ok(sid) = std::env::var(crate::names::var!("SESSION_ID")) {
                if let Ok(id) = sid.parse::<u64>() {
                    params.insert("session_id".to_owned(), Value::from(id));
                }
            }
            Ok(Command::Rpc(RpcCall {
                method: "msg.queue",
                params: Value::Object(params),
                json: json_out,
            }))
        }
        "next" => {
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => {
                        return Err(format!("unknown flag '{other}' for '{CLI} msg next'."));
                    }
                }
            }
            let mut params = Map::new();
            if let Ok(sid) = std::env::var(crate::names::var!("SESSION_ID")) {
                if let Ok(id) = sid.parse::<u64>() {
                    params.insert("session_id".to_owned(), Value::from(id));
                }
            }
            Ok(Command::Rpc(RpcCall {
                method: "msg.next",
                params: Value::Object(params),
                json: json_out,
            }))
        }
        "withdraw" => {
            let mut json_out = false;
            let mut pos = Vec::new();
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => pos.push(other),
                }
            }
            if pos.len() != 1 {
                return Err(concat!(
                    "Usage: ",
                    crate::names::cli!(),
                    " msg withdraw <id> [--json]"
                )
                .to_owned());
            }
            let id = pos[0]
                .parse::<u64>()
                .map_err(|_| format!("invalid message id '{}'", pos[0]))?;
            let mut params = Map::new();
            params.insert("id".to_owned(), Value::from(id));
            if let Ok(sid) = std::env::var(crate::names::var!("SESSION_ID")) {
                let owned = crate::is_tab_owner(&socket_path(), crate::names::var!("TAB_SOCKET"));
                if let (true, Ok(sid_num)) = (owned, sid.parse::<u64>()) {
                    params.insert("from_session_id".to_owned(), Value::from(sid_num));
                }
            }
            Ok(Command::Rpc(RpcCall {
                method: "msg.withdraw",
                params: Value::Object(params),
                json: json_out,
            }))
        }
        other => Err(format!(
            "unknown msg subcommand '{other}'. Usage: {CLI} msg <send|history|queue|next|withdraw>"
        )),
    }
}

fn execute_rpc<W: Write, E: Write>(
    call: &RpcCall,
    socket: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let params = call.params.clone();
    let answer = ask_and_say(stderr, |patience| {
        send_cli_request(socket, call.method, params, patience)
    });
    match answer {
        Ok(result) => {
            if call.json {
                match serde_json::to_string_pretty(&result) {
                    Ok(text) => {
                        let _ = writeln!(stdout, "{text}");
                    }
                    Err(err) => {
                        let _ = writeln!(stderr, "error: failed to format JSON output: {err}");
                        return 1;
                    }
                }
            } else {
                format_human_result(call.method, &result, stdout);
            }
            0
        }
        Err(why) => failed("error", &why, call.json, stdout, stderr),
    }
}

fn format_human_result<W: Write>(method: &str, result: &Value, out: &mut W) {
    match method {
        "profile.current" | "profile.select" => format_profile(result, true, out),
        "profile.roles" => format_profile_roles(result, out),
        "profile.list" => {
            if let Some(profiles) = result["profiles"].as_array() {
                for profile in profiles {
                    format_profile(profile, profile["profile_id"] == result["selected"], out);
                }
            } else {
                write_pretty_fallback(result, out);
            }
        }
        "workspace.list" => format_workspace_list(result, out),
        "workspace.create" => format_workspace_create(result, out),
        "workspace.update" => format_workspace_update(result, out),
        "workspace.select" => format_workspace_select(result, out),
        "workspace.pin" => format_workspace_pin(result, out),
        "workspace.move" => format_workspace_move(result, out),
        "workspace.sort" => format_workspace_sort(result, out),
        "workspace.discover" => format_workspace_discover(result, out),
        "tab.list" => format_tab_list(result, out),
        "tab.open" => format_tab_open(result, out),
        "tab.focus" => format_tab_action("Focused", result, out),
        "tab.pin" => format_tab_pin(result, out),
        "tab.rename" => format_tab_status(result, out),
        "tab.move" => format_tab_move(result, out),
        "tab.sort" => format_tab_sort(result, out),
        "tab.close" => format_tab_action("Closed", result, out),
        "tab.reopen" => format_tab_reopen(result, out),
        "tab.closed" => format_tab_closed(result, out),
        "tab.status" => format_tab_status(result, out),
        "tab.read" => format_tab_read(result, out),
        "tab.send" if result["starting"] == true => {
            format_started("The text is sent when Claude is ready.", result, out);
        }
        "tab.send" => format_tab_action("Sent input to", result, out),
        "msg.send"
            if result["not_started"].is_u64()
                || result["deliveries"]
                    .as_array()
                    .is_some_and(|a| a.len() > 1 && a.iter().any(is_queued)) =>
        {
            format_msg_all(result, out)
        }
        "msg.send" if result["deliveries"][0]["status"] == "queued" => {
            for answer in result["deliveries"].as_array().into_iter().flatten() {
                if answer["status"] == "queued" {
                    let id = answer["id"].as_u64().unwrap_or(0);
                    if let Some(reason) = answer["reason"].as_str() {
                        let _ = writeln!(out, "Queued (id={id}): {reason}.");
                    } else {
                        let _ = writeln!(out, "Queued (id={id}).");
                    }
                } else {
                    write_pretty_fallback(answer, out);
                }
            }
        }
        "msg.send"
            if matches!(
                result["deliveries"][0]["status"].as_str(),
                Some("taken" | "withdrawn")
            ) =>
        {
            for answer in result["deliveries"].as_array().into_iter().flatten() {
                let status = answer["status"].as_str().unwrap_or("unknown");
                let id = answer["id"].as_u64().unwrap_or(0);
                if let Some(reason) = answer["reason"].as_str() {
                    let _ = writeln!(out, "{status} (id={id}): {reason}.");
                } else {
                    let _ = writeln!(out, "{status} (id={id}).");
                }
            }
        }
        "msg.next" => {
            if let Some(body) = result["message"]["message"].as_str() {
                let from = result["message"]["from_label"].as_str().unwrap_or("?");
                if let Some(sid) = result["message"]["from_session_id"].as_u64() {
                    let _ = writeln!(out, "[{from} (#{sid})] {body}");
                } else {
                    let _ = writeln!(out, "[{from}] {body}");
                }
            }
        }
        "msg.queue" => {
            let items = result["messages"].as_array();
            for item in items.into_iter().flatten() {
                let id = item["id"].as_u64().unwrap_or(0);
                let from = item["from_label"].as_str().unwrap_or("?");
                let body = item["message"].as_str().unwrap_or("");
                let _ = writeln!(out, "#{id} [{from}] {body}");
            }
        }
        "msg.send" if is_held(&result["deliveries"][0]) => {
            for answer in result["deliveries"].as_array().into_iter().flatten() {
                if is_held(answer) {
                    format_started(MESSAGE_WAITS, answer, out);
                } else {
                    write_pretty_fallback(answer, out);
                }
            }
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_profile<W: Write>(profile: &Value, selected: bool, out: &mut W) {
    let marker = if selected { "*" } else { " " };
    let name = profile["name"].as_str().unwrap_or("?");
    let id = profile["profile_id"].as_str().unwrap_or("?");
    let source = profile["auth_source"].as_str().unwrap_or("?");
    let count = profile["workspace_count"].as_u64().unwrap_or(0);
    let waiting = profile["waiting"].as_u64().unwrap_or(0);
    let _ = writeln!(
        out,
        "{marker} {name} ({id})  {source}  workspaces={count}  waiting={waiting}"
    );
}

fn format_profile_roles<W: Write>(result: &Value, out: &mut W) {
    let name = result["name"].as_str().unwrap_or("?");
    let id = result["profile_id"].as_str().unwrap_or("?");
    let _ = writeln!(out, "{name} ({id})");
    if let Some(roles) = result["roles"].as_object() {
        for key in crate::roles::AgentRole::NAMES {
            let Some(entry) = roles.get(key) else {
                continue;
            };
            let source = entry["source"].as_str().unwrap_or("default");
            if entry["invalid"].as_bool() == Some(true) {
                let warn = entry["warning"].as_str().unwrap_or("invalid");
                let _ = writeln!(out, "  {key:<9} (invalid, {source}): {warn}");
                continue;
            }
            let agent = entry["agent"].as_str().unwrap_or("?");
            let model = entry["model"].as_str().unwrap_or("-");
            let effort = entry["effort"].as_str().unwrap_or("-");
            let ro = match entry["read_only"].as_bool() {
                Some(true) => "  read_only: true".to_owned(),
                Some(false) => match entry["read_only_reason"].as_str() {
                    Some(reason) => format!("  read_only: false ({reason})"),
                    None => "  read_only: false".to_owned(),
                },
                None => String::new(),
            };
            let _ = writeln!(
                out,
                "  {key:<9} {agent:<7} model={model}  effort={effort}  ({source}){ro}"
            );
            if let Some(warn) = entry["warning"].as_str() {
                let _ = writeln!(out, "            warning: {warn}");
            }
        }
    }
    if let Some(warnings) = result["warnings"].as_array() {
        for w in warnings.iter().filter_map(Value::as_str) {
            let _ = writeln!(out, "  warning: {w}");
        }
    }
}

fn format_workspace_list<W: Write>(result: &Value, out: &mut W) {
    let Some(workspaces) = result.get("workspaces").and_then(Value::as_array) else {
        write_pretty_fallback(result, out);
        return;
    };
    if workspaces.is_empty() {
        let _ = writeln!(out, "(no workspaces)");
        return;
    }
    for ws in workspaces {
        let marker = if ws.get("selected").and_then(Value::as_bool).unwrap_or(false) {
            "*"
        } else {
            " "
        };
        let index = ws.get("index").and_then(Value::as_u64).unwrap_or(0);
        let name = ws.get("name").and_then(Value::as_str).unwrap_or("?");
        let folder = ws.get("folder").and_then(Value::as_str).unwrap_or("~");
        let pinned = ws.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let pin_tag = if pinned { "  [pin]" } else { "" };
        let tabs = ws.get("tab_count").and_then(Value::as_u64).unwrap_or(0);
        let running = ws.get("running").and_then(Value::as_u64).unwrap_or(0);
        let waiting = ws.get("waiting").and_then(Value::as_u64).unwrap_or(0);
        let kind = ws.get("kind").and_then(Value::as_str);

        let mut counts = vec![format!("{tabs} tab{}", if tabs == 1 { "" } else { "s" })];
        if running > 0 {
            counts.push(format!("{running} running"));
        }
        if waiting > 0 {
            counts.push(format!("{waiting} waiting"));
        }
        if let Some(kind) = kind {
            let _ = writeln!(
                out,
                "{marker} [{index}] {name}{pin_tag}  {folder}  [{kind}]  ({})",
                counts.join(", ")
            );
        } else {
            let _ = writeln!(
                out,
                "{marker} [{index}] {name}{pin_tag}  {folder}  ({})",
                counts.join(", ")
            );
        }
    }
}

fn format_workspace_create<W: Write>(result: &Value, out: &mut W) {
    let name = result.get("name").and_then(Value::as_str);
    let index = result.get("index").and_then(Value::as_u64);
    let folder = result.get("folder").and_then(Value::as_str);
    match (name, index, folder) {
        (Some(name), Some(index), Some(folder)) => {
            let _ = writeln!(out, "Created workspace '{name}' [{index}] at {folder}");
        }
        (Some(name), Some(index), None) => {
            let _ = writeln!(out, "Created workspace '{name}' [{index}]");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_workspace_update<W: Write>(result: &Value, out: &mut W) {
    let name = result.get("name").and_then(Value::as_str);
    let index = result.get("index").and_then(Value::as_u64);
    let folder = result.get("folder").and_then(Value::as_str);
    match (name, index, folder) {
        (Some(name), Some(index), Some(folder)) => {
            let _ = writeln!(out, "Updated workspace '{name}' [{index}] at {folder}");
        }
        (Some(name), Some(index), None) => {
            let _ = writeln!(out, "Updated workspace '{name}' [{index}]");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_workspace_select<W: Write>(result: &Value, out: &mut W) {
    let name = result.get("name").and_then(Value::as_str);
    let index = result.get("index").and_then(Value::as_u64);
    match (name, index) {
        (Some(name), Some(index)) => {
            let _ = writeln!(out, "Selected workspace '{name}' [{index}]");
        }
        (Some(name), None) => {
            let _ = writeln!(out, "Selected workspace '{name}'");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_workspace_pin<W: Write>(result: &Value, out: &mut W) {
    let name = result.get("name").and_then(Value::as_str);
    let index = result.get("index").and_then(Value::as_u64);
    let pinned = result.get("pinned").and_then(Value::as_bool);
    match (name, index, pinned) {
        (Some(name), Some(index), Some(true)) => {
            let _ = writeln!(out, "Pinned workspace '{name}' [{index}]");
        }
        (Some(name), Some(index), Some(false)) => {
            let _ = writeln!(out, "Unpinned workspace '{name}' [{index}]");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_workspace_move<W: Write>(result: &Value, out: &mut W) {
    let name = result.get("name").and_then(Value::as_str);
    let index = result.get("index").and_then(Value::as_u64);
    let moved = result.get("moved").and_then(Value::as_bool).unwrap_or(true);
    match (name, index) {
        (Some(name), Some(index)) if moved => {
            let _ = writeln!(out, "Moved workspace '{name}' to [{index}]");
        }
        (Some(name), Some(index)) => {
            let _ = writeln!(out, "Workspace '{name}' stayed at [{index}]");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_workspace_sort<W: Write>(result: &Value, out: &mut W) {
    if let Some(order) = result
        .get("order")
        .or_else(|| result.get("workspace_sort"))
        .and_then(Value::as_str)
    {
        let _ = writeln!(out, "Sorted workspaces by {order}");
    } else {
        write_pretty_fallback(result, out);
    }
}

fn format_workspace_discover<W: Write>(result: &Value, out: &mut W) {
    let Some(kind) = result.get("kind").and_then(Value::as_str) else {
        write_pretty_fallback(result, out);
        return;
    };
    let root = result
        .get("root")
        .or_else(|| result.get("folder"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let _ = writeln!(out, "kind: {kind}");
    if !root.is_empty() {
        let _ = writeln!(out, "root: {root}");
    }
    if let Some(worktrees) = result.get("worktrees").and_then(Value::as_array) {
        for wt in worktrees {
            format_discovery_entry("worktree", wt, out);
        }
    }
    if let Some(repos) = result.get("repos").and_then(Value::as_array) {
        for repo in repos {
            format_discovery_entry("repo", repo, out);
        }
    }
}

fn format_discovery_entry<W: Write>(label: &str, entry: &Value, out: &mut W) {
    let name = entry.get("name").and_then(Value::as_str).unwrap_or("?");
    let path = entry.get("path").and_then(Value::as_str).unwrap_or("");
    let branch = entry.get("branch").and_then(Value::as_str).unwrap_or("-");
    let sessions: Vec<String> = entry
        .get("open_session_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|id| format!("#{id}"))
                .collect()
        })
        .unwrap_or_default();
    let _ = write!(out, "  {label}  {name}  ({branch})  {path}");
    if !sessions.is_empty() {
        let _ = write!(out, "  [open: {}]", sessions.join(", "));
    }
    let ids = entry["not_started_tab_ids"].as_array();
    let ids: Vec<&str> = ids
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !ids.is_empty() {
        let _ = write!(out, "  [not started: {}]", ids.join(", "));
    }
    let _ = writeln!(out);
}

fn format_tab_list<W: Write>(result: &Value, out: &mut W) {
    let Some(tabs) = result.get("tabs").and_then(Value::as_array) else {
        write_pretty_fallback(result, out);
        return;
    };
    if tabs.is_empty() {
        let _ = writeln!(out, "(no tabs)");
        return;
    }
    for tab in tabs {
        let marker = if tab.get("active").and_then(Value::as_bool).unwrap_or(false) {
            "*"
        } else {
            " "
        };
        let id = tab
            .get("session_id")
            .and_then(Value::as_u64)
            .map(|id| format!("#{id}"))
            .unwrap_or_else(|| "#-".to_owned());
        let workspace = tab.get("workspace").and_then(Value::as_str).unwrap_or("?");
        let index = tab.get("index").and_then(Value::as_u64).unwrap_or(0);
        let program = tab
            .get("program")
            .and_then(Value::as_str)
            .unwrap_or("shell");
        let status = match tab.get("status").and_then(Value::as_str) {
            Some("not_started") => "Not started",
            status => status.unwrap_or("Idle"),
        };
        let branch = tab.get("branch").and_then(Value::as_str).unwrap_or("-");
        let folder = tab.get("folder").and_then(Value::as_str).unwrap_or("~");
        let pinned = tab.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let pin_tag = if pinned { "  [pin]" } else { "" };
        let session_name = tab
            .get("session_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let name_tag = session_name.map(|n| format!("  {n}")).unwrap_or_default();
        let summary = tab.get("task_summary").and_then(Value::as_str);

        if let Some(summary) = summary {
            let _ = writeln!(
                out,
                "{marker} {id}  [{workspace}:{index}]{pin_tag}  {program}  {status}{name_tag}  ({branch})  {folder}  — {summary}"
            );
        } else {
            let _ = writeln!(
                out,
                "{marker} {id}  [{workspace}:{index}]{pin_tag}  {program}  {status}{name_tag}  ({branch})  {folder}"
            );
        }
    }
}

fn format_tab_open<W: Write>(result: &Value, out: &mut W) {
    let id = tab_named(result);
    let workspace = result.get("workspace").and_then(Value::as_str);
    let folder = result.get("folder").and_then(Value::as_str);
    let reused = result
        .get("reused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verb = if reused { "Reused" } else { "Opened" };
    match (id, workspace, folder) {
        (Some(id), Some(workspace), Some(folder)) => {
            let _ = writeln!(out, "{verb} tab {id} in '{workspace}' ({folder})");
        }
        (Some(id), _, _) => {
            let _ = writeln!(out, "{verb} tab {id}");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_tab_pin<W: Write>(result: &Value, out: &mut W) {
    let id = tab_named(result);
    let pinned = result.get("pinned").and_then(Value::as_bool);
    match (id, pinned) {
        (Some(id), Some(true)) => {
            let _ = writeln!(out, "Pinned tab {id}");
        }
        (Some(id), Some(false)) => {
            let _ = writeln!(out, "Unpinned tab {id}");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_tab_move<W: Write>(result: &Value, out: &mut W) {
    let id = tab_named(result);
    let index = result.get("index").and_then(Value::as_u64);
    let moved = result.get("moved").and_then(Value::as_bool).unwrap_or(true);
    match (id, index) {
        (Some(id), Some(index)) if moved => {
            let _ = writeln!(out, "Moved tab {id} to index {index}");
        }
        (Some(id), Some(index)) => {
            let _ = writeln!(out, "Tab {id} stayed at index {index}");
        }
        _ => write_pretty_fallback(result, out),
    }
}

fn format_tab_sort<W: Write>(result: &Value, out: &mut W) {
    let order = result
        .get("order")
        .or_else(|| result.get("tab_sort"))
        .and_then(Value::as_str);
    let workspace = result.get("workspace").and_then(Value::as_str);
    match (workspace, order) {
        (Some(ws), Some(order)) => {
            let _ = writeln!(out, "Sorted tabs in '{ws}' by {order}");
        }
        (None, Some(order)) => {
            let _ = writeln!(out, "Sorted tabs by {order}");
        }
        _ => write_pretty_fallback(result, out),
    }
}

const MESSAGE_WAITS: &str = "The message is delivered when Claude is ready.";

/// The message waits for the Claude of a tab that starts.
fn is_held(delivery: &Value) -> bool {
    delivery["status"] == "starting"
}

fn format_started<W: Write>(then: &str, tab: &Value, out: &mut W) {
    let name = tab["name"].as_str().unwrap_or("?");
    let _ = writeln!(out, "Started tab '{name}'. {then}");
}

fn is_queued(delivery: &Value) -> bool {
    delivery["status"] == "queued"
}

/// The answer to `msg send @all` when it left tabs out.
fn format_msg_all<W: Write>(result: &Value, out: &mut W) {
    let all = result["deliveries"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let failed = |answer: &&Value| answer["status"] == "failed";
    let held = |answer: &&Value| is_held(answer);
    let queued = |answer: &&Value| is_queued(answer);
    let ended_in_queue =
        |answer: &&Value| matches!(answer["status"].as_str(), Some("taken" | "withdrawn"));
    let sent = all.len()
        - all
            .iter()
            .filter(|a| failed(a) || held(a) || queued(a) || ended_in_queue(a))
            .count();
    let queued_count = all.iter().filter(queued).count();
    let tabs = |count: u64| if count == 1 { "tab" } else { "tabs" };
    let left = result["not_started"].as_u64().unwrap_or(0);
    let have = if left == 1 { "has" } else { "have" };
    if queued_count > 0 {
        let _ = writeln!(
            out,
            "Delivered to {sent} {}. Queued for {queued_count} {}. Not sent to {left} {} that {have} not started.",
            tabs(sent as u64),
            tabs(queued_count as u64),
            tabs(left)
        );
    } else {
        let _ = writeln!(
            out,
            "Delivered to {sent} {}. Not sent to {left} {} that {have} not started.",
            tabs(sent as u64),
            tabs(left)
        );
    }
    for answer in all.iter().filter(queued) {
        let id = answer["id"].as_u64().unwrap_or(0);
        let name = answer["name"].as_str().unwrap_or("?");
        if let Some(reason) = answer["reason"].as_str() {
            let _ = writeln!(out, "Queued for '{name}' (id={id}): {reason}.");
        } else {
            let _ = writeln!(out, "Queued for '{name}' (id={id}).");
        }
    }
    for answer in all.iter().filter(ended_in_queue) {
        let status = answer["status"].as_str().unwrap_or("unknown");
        let id = answer["id"].as_u64().unwrap_or(0);
        let name = answer["name"].as_str().unwrap_or("?");
        let _ = writeln!(out, "{status} for '{name}' (id={id}).");
    }
    for answer in all.iter().filter(held) {
        format_started(MESSAGE_WAITS, answer, out);
    }
    for answer in all.iter().filter(failed) {
        write_pretty_fallback(answer, out);
    }
}

/// How the output names a tab: a tab that has not started has no number.
fn tab_named(result: &Value) -> Option<String> {
    if let Some(id) = result["session_id"].as_u64() {
        return Some(format!("#{id}"));
    }
    let name = result["session_name"]
        .as_str()
        .or(result["name"].as_str())?;
    Some(format!("'{name}'"))
}

fn format_tab_action<W: Write>(verb: &str, result: &Value, out: &mut W) {
    if let Some(tab) = tab_named(result) {
        let _ = writeln!(out, "{verb} tab {tab}");
    } else {
        write_pretty_fallback(result, out);
    }
}

fn format_tab_reopen<W: Write>(result: &Value, out: &mut W) {
    let id = result.get("session_id").and_then(Value::as_u64);
    let workspace = result.get("workspace").and_then(Value::as_str);
    let revived = result
        .get("revived_live")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let resumed = result
        .get("resumed_claude")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let checking = result["claude_resume"] == "checking";
    let mode = if revived {
        "live"
    } else if resumed {
        "resumed claude"
    } else if checking {
        "checking claude"
    } else {
        "cold"
    };
    match (id, workspace) {
        (Some(id), Some(ws)) => {
            let _ = writeln!(out, "Reopened tab #{id} in '{ws}' ({mode})");
        }
        (Some(id), None) => {
            let _ = writeln!(out, "Reopened tab #{id} ({mode})");
        }
        _ => write_pretty_fallback(result, out),
    }
    if let Some(error) = result["shell_error"].as_str() {
        let _ = writeln!(out, "Its shell did not start: {error}");
    }
}

fn format_tab_closed<W: Write>(result: &Value, out: &mut W) {
    let Some(closed) = result.get("closed").and_then(Value::as_array) else {
        write_pretty_fallback(result, out);
        return;
    };
    if closed.is_empty() {
        let _ = writeln!(out, "(no closed tabs)");
        return;
    }
    for entry in closed {
        let index = entry.get("index").and_then(Value::as_u64).unwrap_or(0);
        let workspace = entry
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let folder = entry.get("folder").and_then(Value::as_str).unwrap_or("~");
        let live = entry.get("live").and_then(Value::as_bool).unwrap_or(false);
        let state = if live { "live" } else { "cold" };
        let secs = entry
            .get("seconds_ago")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let name_tag = entry
            .get("session_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|n| format!("  {n}"))
            .unwrap_or_default();
        let claude_tag = entry
            .get("claude_session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| format!("  (claude:{id})"))
            .unwrap_or_default();
        let waiting_tag = entry
            .get("waiting_claude_session_id")
            .and_then(Value::as_str)
            .map(|id| format!("  (waiting claude:{id})"))
            .unwrap_or_default();
        let further_tag: String = entry
            .get("further_waiting_session_ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|id| format!("  (waiting claude:{id})"))
            .collect();
        let _ = writeln!(
            out,
            "[{index}]  [{workspace}]  {state}  {secs}s ago{name_tag}  {folder}{claude_tag}{waiting_tag}{further_tag}"
        );
    }
}

fn format_tab_status<W: Write>(result: &Value, out: &mut W) {
    let Some(obj) = result.as_object() else {
        write_pretty_fallback(result, out);
        return;
    };
    let fields = [
        "session_id",
        "profile_id",
        "auth_source",
        "tab_id",
        "workspace",
        "index",
        "name",
        "session_name",
        "folder",
        "path",
        "branch",
        "program",
        "status",
        "task_summary",
        "exit",
        "active",
        "pinned",
    ];
    let mut wrote_any = false;
    for key in fields {
        if let Some(val) = obj.get(key) {
            if !val.is_null() {
                wrote_any = true;
                match val {
                    Value::String(s) => {
                        let _ = writeln!(out, "{key}: {s}");
                    }
                    other => {
                        let _ = writeln!(out, "{key}: {other}");
                    }
                }
            }
        }
    }
    if !wrote_any {
        write_pretty_fallback(result, out);
    }
}

fn format_tab_read<W: Write>(result: &Value, out: &mut W) {
    if let Some(text) = result.get("text").and_then(Value::as_str) {
        if !text.is_empty() {
            let _ = write!(out, "{text}");
            if !text.ends_with('\n') {
                let _ = writeln!(out);
            }
        }
        return;
    }
    if let Some(lines) = result.get("lines").and_then(Value::as_array) {
        for line in lines {
            if let Some(s) = line.as_str() {
                let _ = writeln!(out, "{s}");
            }
        }
        return;
    }
    write_pretty_fallback(result, out);
}

fn write_pretty_fallback<W: Write>(result: &Value, out: &mut W) {
    if let Ok(text) = serde_json::to_string_pretty(result) {
        let _ = writeln!(out, "{text}");
    }
}

/// Returns usage text for the given [`HelpTopic`].
pub fn help_text(topic: HelpTopic) -> &'static str {
    match topic {
        HelpTopic::Ask => concat!(
            "Usage: ",
            crate::names::cli!(),
            " ask [--timeout SECONDS] [--to <tab>] < question.json\n\n",
            "Shows 1 to 4 questions of choices below the terminal of this tab, waits for the\n",
            "answer and writes it as JSON. It is never a permission.\n\n",
            "{\"questions\": [{\"name\": \"Login\", \"question\": \"Which sign-in?\",\n",
            "  \"multiple\": false, \"options\": [\n",
            "    {\"label\": \"Google\", \"description\": \"No passwords.\", \"recommended\": true},\n",
            "    {\"label\": \"Email\"}]}]}\n"
        ),
        HelpTopic::Pipeline if !crate::hive::enabled() => {
            concat!("Hive pipelines are off in this ", crate::names::app!(), ". Use scripts/hive-preview to try them.\n")
        }
        HelpTopic::Pipeline => crate::hive::cli::HELP,
        HelpTopic::Update => concat!(
            "Usage: ", crate::names::cli!(), " update [--check] [--yes] [--version X.Y.Z]\n\n",
            "Installs the newest published release over the app that runs this command. ",
            "No tab is stopped and nothing is restarted.\n",
            "  --check      only show the installed and the newest version\n",
            "  --yes        do not ask whether to install the version\n",
            "  --version    install this version, from 0.8.0 on\n",
        ),
        HelpTopic::Setup => crate::setup_permission::usage(),
        HelpTopic::Restart => concat!(
            "Usage: ", crate::names::cli!(), " restart\n\n",
            "Restarts the ", crate::names::app!(), " window and waits until its tabs are back. ",
            "Tabs in ", crate::names::daemon!(), " keep running. When tabs would end, the window asks first.\n",
        ),
        HelpTopic::Main => {
            static TEXT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
                concat!(
            concat!(crate::names::cli!(), " — terminal for running many AI coding agents side by side\n\n"),
            "USAGE:\n",
            concat!("  ", crate::names::cli!(), "                          Launch the ", crate::names::app!(), " GUI\n"),
            concat!("  ", crate::names::cli!(), " --version [--json]       Show ", crate::names::app!(), ", Rush, Weave and Surface versions\n"),
            concat!("  ", crate::names::cli!(), " ws <subcommand>          Manage workspaces (alias: workspace)\n"),
            concat!("  ", crate::names::cli!(), " tab <subcommand>         Manage terminal tabs\n"),
            concat!("  ", crate::names::cli!(), " ", crate::new_work::group!(), " ", crate::new_work::verb!(), " <name>            New worktree, tab and agent (help ", crate::new_work::group!(), ")\n"),
            concat!("  ", crate::names::cli!(), " tty -- <program> [args]  Wait for an interactive command in a temporary tab\n"),
            concat!("  ", crate::names::cli!(), " ask                      Show the user choices and wait for the answer\n"),
            concat!("  ", crate::names::cli!(), " restart                  Restart the window; the tabs keep running\n"),
            concat!("  ", crate::names::cli!(), " update [--check]         Install the newest release (help update)\n"),
            concat!("  ", crate::names::cli!(), " setup permission         Configure agent permission policy (help setup)\n"),
            concat!("  ", crate::names::cli!(), " inside [--json]          Ends with 0 in a tab, else with 1\n"),
            concat!("  ", crate::names::cli!(), " mcp                      Run MCP JSON-RPC 2.0 server over stdio\n"),
            concat!("  ", crate::names::cli!(), " help agent               Coordinate workspaces, tabs, and agents\n"),
            concat!("  ", crate::names::cli!(), " agent models [--agent <name>] [--refresh] [--json]\n"),
            concat!("  ", crate::names::cli!(), " help [ws|tab|mcp]        Show help\n\n"),
            concat!("  ", crate::names::cli!(), " profile list | current | select <name-or-id> [--json]\n"),
            concat!("  ", crate::names::cli!(), " profile roles [set|reset ...] [--profile <name-or-id>] [--json]\n"),
            "WORKSPACE COMMANDS:\n",
            concat!("  ", crate::names::cli!(), " ws list [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws create <folder> [--name <name>] [--worktree-layout grouped|alongside] [--bg] [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws update [workspace] [--name <name>] [--worktree-layout grouped|alongside] [--folder <dir>] [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws select <workspace> [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws pin <workspace> [--unpin | --toggle] [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws unpin <workspace> [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws move <workspace> (--up | --down | --to <index>) [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws sort <manual|status|name|recent> [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws discover [workspace] [--json]\n\n"),
            "TAB COMMANDS:\n",
            concat!("  ", crate::names::cli!(), " tab list [--ws <ws>] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab open [--ws <ws>] [--cwd <dir>] [--auth-source oauth|api_key]\n"),
            "                  [--role {roles}] [--writable]\n",
            "                  [--agent claude|agy|codex] [--model <model>] [--effort <level>]\n",
            "                  [--prompt <text> | --prompt-file <file>]\n",
            "                  [--worktree <name>] [--branch <br>] [--base <ref>] [--cmd <cmd>]\n",
            "                  [--session-name <name>] [--reuse] [--bg] [--json]\n",
            concat!("  ", crate::names::cli!(), " tab focus <id> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab pin <id> [--unpin | --toggle] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab unpin <id> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab rename <tab> <name> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab move <id> (--left | --right | --to <index>) [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab sort [--ws <ws>] <manual|status|name|recent> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab close <id> [--force] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab reopen [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab closed [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab status <id> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab read <id> [--lines <n>] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab send <id> <text> [--no-enter] [--paste] [--json]\n\n"),
            "MESSAGES (immediate terminal input):\n",
            concat!("  ", crate::names::cli!(), " msg send <to> <message> [--when-idle] [--json]\n"),
            concat!("  ", crate::names::cli!(), " msg history [--ws <ws>] [--session <id>] [--limit <n>] [--json]\n"),
            concat!("  ", crate::names::cli!(), " msg queue [--json]\n"),
            concat!("  ", crate::names::cli!(), " msg next [--json]\n"),
            concat!("  ", crate::names::cli!(), " msg withdraw <id> [--json]\n\n"),
            "EXIT CODES:\n",
            "  0  Carried out\n",
            "  1  Not carried out. 2: the command line is wrong\n",
            "  3  Not known: look before you try again. --json prints \"outcome\": \"unknown\"\n",
            "  'tty' passes on the code of its program, and uses 125 for its own errors.\n",
            "  'restart': 0 restarted, 1 waits for a yes in the window, 2 not started, 3 failed or\n",
            "  not known.\n\n",
            "ENVIRONMENT:\n",
            concat!("  ", crate::names::var_prefix!(), "TAB_ID     Stable UUID of the calling tab\n"),
            concat!("  ", crate::names::var_prefix!(), "SESSION_ID Numeric ID of the calling tab, independent of focus\n"),
            concat!("  ", crate::names::var_prefix!(), "SOCKET     Control socket path (default: /tmp/", crate::names::cli!(), "-ctl-<uid>.sock)\n"),
            concat!("  ", crate::names::var_prefix!(), "WORKSPACE  Default workspace for 'ws update', 'ws discover', 'tab open', and 'tab sort'\n"),
                )
                .replace("{roles}", crate::roles::names_pipe())
            });
            TEXT.as_str()
        }
        HelpTopic::Agent => concat!(
            include_str!("../docs/agent-context.md"),
            "\n",
            include_str!("../docs/agent-guide.md"),
        ),
        HelpTopic::Tty => concat!(
            concat!("Usage: ", crate::names::cli!(), " tty -- <program> [args...]\n"),
            "Run in a fresh interactive tab in the current directory. Wait for the exit code.\n",
            "Only a status summary is returned. Enter secrets in the new terminal, never in arguments.\n",
            "Closing the tab cancels the command (exit 130).\n",
        ),
        HelpTopic::Worktree => {
            static TEXT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
                let raw = include_str!("../plugin/skills/new-wt/SKILL.md");
                let skill = raw
                    .strip_prefix("---\n")
                    .and_then(|rest| rest.split_once("\n---\n"))
                    .map_or(raw, |(_, body)| body)
                    .trim();
                format!(
                    concat!(
                        "Usage: {}\n\n",
                        "Make a new worktree on a new branch, open a tab in it and start an agent there.\n",
                        "Without --base, main is fetched from origin and the branch starts at origin/main;\n",
                        "a repository without a remote uses its local main. A folder or branch that exists\n",
                        "is an error. The task is passed to the agent as one argument.\n\n",
                        "{}\n",
                    ),
                    crate::new_work::usage(),
                    skill
                )
            });
            TEXT.as_str()
        }
        HelpTopic::Workspace => concat!(
            "USAGE:\n",
            concat!("  ", crate::names::cli!(), " ws list [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws create <folder> [--name <name>] [--worktree-layout grouped|alongside] [--bg] [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws update [workspace] [--name <name>] [--worktree-layout grouped|alongside] [--folder <dir>] [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws select <workspace> [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws pin <workspace> [--unpin | --toggle] [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws unpin <workspace> [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws move <workspace> (--up | --down | --to <index>) [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws sort <manual|status|name|recent> [--json]\n"),
            concat!("  ", crate::names::cli!(), " ws discover [workspace] [--json]\n"),
        ),
        HelpTopic::Tab => {
            static TEXT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
                concat!(
            "USAGE:\n",
            concat!("  ", crate::names::cli!(), " tab list [--ws <ws>] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab open [--ws <ws>] [--cwd <dir>] [--auth-source oauth|api_key]\n"),
            "                  [--role {roles}] [--writable]\n",
            "                  [--agent claude|agy|codex] [--model <model>] [--effort <level>]\n",
            "                  [--prompt <text> | --prompt-file <file>]\n",
            "                  [--worktree <name>] [--branch <br>] [--base <ref>] [--cmd <cmd>]\n",
            "                  [--session-name <name>] [--reuse] [--bg] [--json]\n",
            concat!("  ", crate::names::cli!(), " tab focus <id> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab pin <id> [--unpin | --toggle] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab unpin <id> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab rename <tab> <name> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab move <id> (--left | --right | --to <index>) [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab sort [--ws <ws>] <manual|status|name|recent> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab close <id> [--force] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab reopen [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab closed [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab status <id> [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab read <id> [--lines <n>] [--json]\n"),
            concat!("  ", crate::names::cli!(), " tab send <id> <text> [--no-enter] [--paste] [--json]\n\n"),
            "<id> is the number, the tab id or the name of a tab. A tab that has not\n",
            "started has no number (#-). 'tab focus' starts it.\n",
                )
                .replace("{roles}", crate::roles::names_pipe())
            });
            TEXT.as_str()
        }
        HelpTopic::Mcp => concat!(
            "USAGE:\n",
            concat!("  ", crate::names::cli!(), " mcp\n\n"),
            "Runs a Model Context Protocol (MCP) JSON-RPC 2.0 server over stdin/stdout,\n",
            concat!("using the control socket in ", crate::names::var_prefix!(), "SOCKET\n"),
            concat!("(default: /tmp/", crate::names::cli!(), "-ctl-<uid>.sock).\n"),
        ),
    }
}

/// `rusterm restart`: asks the running window to restart, then waits for the
/// answer of the new window in `restart.json`.
fn restart_from_cli(socket: &Path, stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let dir = crate::restart_window::data_dir();
    let wait = std::time::Duration::from_secs(60);
    restart_from_cli_in(socket, dir, wait, stdout, stderr)
}

fn restart_from_cli_in(
    socket: &Path,
    dir: Option<PathBuf>,
    wait: std::time::Duration,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    use crate::restart::{exit_code, outcome, read_marker, State};
    let answer = ask_and_say(stderr, |patience| {
        crate::caller::ask(socket, "app.restart", json!({}), patience)
    });
    let reply = match answer {
        Ok(reply) => reply,
        Err(err) => {
            let _ = writeln!(stderr, "{CLI} restart: {err}");
            return match err.outcome {
                Outcome::NotDone => 2,
                Outcome::Unknown => 3,
            };
        }
    };
    if let Some(tabs) = reply["needs_confirm"].as_u64() {
        let _ = writeln!(
            stderr,
            "{CLI} restart: {tabs} tabs would end; confirm in the {APP} window"
        );
        return 1;
    }
    let Some(token) = reply["token"].as_str().map(str::to_owned) else {
        let _ = writeln!(
            stderr,
            "{CLI} restart: the window did not give a restart token"
        );
        return 3;
    };
    let Some(dir) = dir else {
        let _ = writeln!(stderr, "{CLI} restart: cannot find the {APP} folder");
        return 3;
    };
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Some(marker) = read_marker(&dir).filter(|m| m.token == token) {
            if matches!(
                marker.state,
                State::Attached | State::Failed | State::NotStarted
            ) {
                let code = exit_code(outcome(&marker));
                let _ = match code {
                    0 => writeln!(stdout, "{CLI} restart: attached"),
                    _ => writeln!(
                        stderr,
                        "{CLI} restart: {}",
                        marker.reason.as_deref().unwrap_or("failed")
                    ),
                };
                return code;
            }
        }
        if std::time::Instant::now() >= deadline {
            let _ = writeln!(
                stderr,
                "{CLI} restart: no answer after {} s",
                wait.as_secs()
            );
            return 3;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

#[cfg(test)]
mod restart_command_tests {
    use super::*;
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    /// A control socket that answers one request with `result`, and keeps what
    /// was asked.
    fn server(name: &str, result: serde_json::Value) -> (PathBuf, std::thread::JoinHandle<String>) {
        let socket = PathBuf::from(format!("/tmp/hg-rc-{}-{name}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let asked = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            let mut writer = stream;
            let body = serde_json::json!({ "id": request["id"], "ok": true, "result": result });
            writeln!(writer, "{body}").unwrap();
            request["method"].as_str().unwrap_or_default().to_owned()
        });
        (socket, asked)
    }

    fn marker_dir(name: &str, state: &str, reason: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hg-rc-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = serde_json::json!({
            "token": "tok", "old": { "pid": 1, "started": 1 }, "build": "0+a",
            "state": state, "reason": reason, "tabs": 2, "created": 1,
        });
        std::fs::write(dir.join("restart.json"), marker.to_string()).unwrap();
        dir
    }

    fn run(name: &str, state: &str, reason: Option<&str>) -> (i32, String, String, String) {
        let (socket, asked) = server(name, serde_json::json!({ "token": "tok" }));
        let dir = marker_dir(name, state, reason);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = restart_from_cli_in(
            &socket,
            Some(dir.clone()),
            Duration::from_millis(600),
            &mut out,
            &mut err,
        );
        let method = asked.join().unwrap();
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_dir_all(&dir);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            method,
        )
    }

    #[test]
    fn restart_asks_app_restart_and_exits_0_when_the_tabs_are_attached() {
        let (code, out, _, method) = run("ok", "attached", None);
        assert_eq!((code, method.as_str()), (0, "app.restart"));
        assert!(out.contains("attached"), "{out}");
    }

    #[test]
    fn a_failed_restart_exits_3_with_the_reason() {
        let (code, _, err, _) = run("fail", "failed", Some("tabs differ"));
        assert_eq!(code, 3);
        assert!(err.contains("tabs differ"), "{err}");
    }

    #[test]
    fn a_new_window_that_never_started_exits_2() {
        assert_eq!(run("ns", "not_started", Some("no window")).0, 2);
    }

    #[test]
    fn no_final_answer_exits_3_after_the_wait() {
        let (code, _, err, _) = run("wait", "started", None);
        assert_eq!(code, 3);
        assert!(err.contains("no answer"), "{err}");
    }

    #[test]
    fn no_running_window_exits_2() {
        let socket = PathBuf::from(format!("/tmp/hg-rc-{}-none.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = restart_from_cli_in(&socket, None, Duration::ZERO, &mut out, &mut err);
        assert_eq!(code, 2);
    }

    /// The window can restart all the same.
    #[test]
    fn a_window_that_ends_before_it_answers_exits_3() {
        let socket = PathBuf::from(format!("/tmp/hg-rc-{}-gone.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let asked = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(stream)
                .read_line(&mut line)
                .unwrap();
        });
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = restart_from_cli_in(&socket, None, Duration::ZERO, &mut out, &mut err);
        asked.join().unwrap();
        let _ = std::fs::remove_file(&socket);
        assert_eq!(code, 3);
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("nobody knows"), "{err}");
    }

    #[test]
    fn a_restart_that_needs_a_yes_in_the_window_exits_1() {
        let (socket, asked) = server("confirm", serde_json::json!({ "needs_confirm": 3 }));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = restart_from_cli_in(&socket, None, Duration::ZERO, &mut out, &mut err);
        asked.join().unwrap();
        let _ = std::fs::remove_file(&socket);
        assert_eq!(code, 1);
        assert!(String::from_utf8(err).unwrap().contains("3 tabs would end"));
    }

    #[test]
    fn restart_is_a_command_of_the_cli() {
        let args = ["rusterm".to_owned(), "restart".to_owned()];
        assert_eq!(parse_command(&args, None), Some(Ok(Command::Restart)));
    }

    #[test]
    fn help_or_an_unknown_argument_does_not_restart() {
        let parse = |rest: &[&str]| {
            let args = ["rusterm", "restart"].iter().chain(rest);
            let args: Vec<String> = args.map(|arg| (*arg).to_owned()).collect();
            parse_command(&args, None).unwrap()
        };
        for help in ["--help", "-h"] {
            let Ok(Command::Help(topic)) = parse(&[help]) else {
                panic!("{help} is no help");
            };
            assert!(help_text(topic).contains("rusterm restart"));
        }
        for wrong in [&["--force"][..], &["now"], &["--help", "now"]] {
            let error = parse(wrong).unwrap_err();
            assert!(error.contains("rusterm restart"), "{error}");
        }
    }
}

#[cfg(test)]
mod waiting_id_tests {
    use super::*;

    #[test]
    fn a_closed_tab_shows_its_waiting_id() {
        let result = serde_json::json!({ "closed": [
            { "index": 0, "workspace": "a", "folder": "/p",
              "waiting_claude_session_id": "x" }] });
        let mut out = Vec::new();
        format_tab_closed(&result, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("(waiting claude:x)"), "{text}");
    }
}

#[cfg(test)]
mod not_started_tests {
    use super::*;

    #[test]
    fn a_message_to_all_says_how_many_tabs_have_not_started() {
        let said = |deliveries: Value, left: u64| {
            let mut out = Vec::new();
            let answer = json!({ "deliveries": deliveries, "not_started": left });
            format_human_result("msg.send", &answer, &mut out);
            String::from_utf8(out).unwrap()
        };
        let sent = json!({ "status": "delivered" });
        assert_eq!(
            said(json!([sent, sent]), 2),
            "Delivered to 2 tabs. Not sent to 2 tabs that have not started.\n"
        );
        assert_eq!(
            said(json!([sent]), 1),
            "Delivered to 1 tab. Not sent to 1 tab that has not started.\n"
        );
        let failed = json!({ "status": "failed", "reason": "a question waits" });
        let text = said(json!([sent, failed]), 1);
        assert!(text.starts_with("Delivered to 1 tab. "), "{text}");
        assert!(text.contains("a question waits"), "{text}");
    }

    #[test]
    fn queued_message_with_reason_is_never_treated_as_failed() {
        let mut out = Vec::new();
        let single = json!({
            "deliveries": [{
                "id": 7,
                "name": "worker",
                "status": "queued",
                "reason": "what the user typed last is not to be seen in the input box yet; wait 10 s and send it again",
            }]
        });
        format_human_result("msg.send", &single, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("Queued (id=7): "), "{text}");
        assert!(!text.to_lowercase().contains("failed"), "{text}");

        let mut out = Vec::new();
        let all = json!({
            "deliveries": [
                { "status": "delivered", "name": "a" },
                { "id": 8, "name": "b", "status": "queued", "reason": "the input box cannot be read" },
            ],
            "not_started": 0,
        });
        format_human_result("msg.send", &all, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Delivered to 1 tab."), "{text}");
        assert!(text.contains("Queued for 1 tab."), "{text}");
        assert!(
            text.contains("Queued for 'b' (id=8): the input box cannot be read."),
            "{text}"
        );
        assert!(!text.to_lowercase().contains("failed"), "{text}");
    }
}

#[cfg(test)]
mod ask_forwarding_tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn parse_ask_accepts_to_and_timeout_in_either_order() {
        assert_eq!(
            parse_ask(&s(&[])),
            Ok(Command::Ask {
                timeout: None,
                to: None,
            })
        );
        assert_eq!(
            parse_ask(&s(&["--to", "console"])),
            Ok(Command::Ask {
                timeout: None,
                to: Some("console".to_owned()),
            })
        );
        assert_eq!(
            parse_ask(&s(&["--to=core:console", "--timeout", "15"])),
            Ok(Command::Ask {
                timeout: Some(std::time::Duration::from_secs(15)),
                to: Some("core:console".to_owned()),
            })
        );
        assert_eq!(
            parse_ask(&s(&["--timeout", "30", "--to", "ops"])),
            Ok(Command::Ask {
                timeout: Some(std::time::Duration::from_secs(30)),
                to: Some("ops".to_owned()),
            })
        );
        assert!(parse_ask(&s(&["--to", ""])).is_err());
        assert!(parse_ask(&s(&["--to"])).is_err());
        assert!(parse_ask(&s(&["--to", "a", "--to", "b"])).is_err());
        assert!(parse_ask(&s(&["--timeout", "0", "--to", "console"])).is_err());
        assert!(parse_ask(&s(&["--unknown", "x"])).is_err());
    }
}
