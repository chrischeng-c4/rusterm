//! rusterm: a terminal for running many AI coding agents side by side.
//!
//! A profile owns named workspaces, each containing terminal sessions.
//! A workspace can point to any folder, including a group of repositories.
//!
//! Weave is the framework and Surface is the component library. [`Rusterm`] is
//! plain data with no signals; [`app`] puts it in one Weave signal, and the
//! view reads that signal.

use crate::caller::Outcome;
use crate::claude_session::ClaudeSessionInfo;
use crate::names::{APP, CLI, DAEMON};
use crate::strip::StripController;
/// `tests/support/home.rs` names the crate as the files in `tests/` do.
#[cfg(test)]
extern crate self as rusterm;

pub mod agent_catalog;
pub mod agent_signin;
mod agy_resume;
mod agy_scan;
mod agy_shell;
#[cfg(test)]
mod agy_tab_tests;
mod app_rush;
pub mod auth;
use crate::tab_id::TabRef;
mod ask;
pub mod auto_nudge;
pub mod awake;
#[cfg(test)]
mod awake_tests;
mod build_info;
mod caller;
mod cells;
mod claude_scan;
pub mod claude_session;
mod claude_tab;
pub mod cli;
mod closed_tabs;
mod composed;
pub(crate) mod context_usage;
#[cfg(test)]
mod context_usage_tests;
mod context_view;
pub mod control;
mod copies;
pub mod daemon;
pub mod daemon_client;
mod daemon_upgrade;
mod deliver;
mod dialog;
pub mod discover;
mod effort;
#[cfg(test)]
mod effort_tests;
mod folder;
mod git_head;
mod git_run;
mod held_text;
mod hive;
mod hive_view;
#[cfg(test)]
#[path = "../tests/support/home.rs"]
mod home;
mod input;
mod input_box;
pub mod input_sign;
mod key_look;
#[cfg(test)]
mod key_look_tests;
mod last_keys;
mod later;
mod layouts;
mod messages_view;
mod msg_queue;
mod msg_queue_view;
#[cfg(test)]
mod thread_cost;
use later::Reply;
use quick_tabs::{
    close_quick_tab_picker, create_quick_tab_worktree, open_quick_tab_picker,
    pick_quick_tab_target, QuickTabPicker,
};
mod inspector;
#[cfg(test)]
mod inspector_tests;
pub mod judge;
pub mod judge_claude;
pub mod judge_route;
mod judge_view;
mod link_box;
mod link_files;
pub(crate) mod links;
mod live;
mod look;
pub mod mcp;
pub mod move_in;
pub mod move_view;
#[cfg(test)]
mod move_view_tests;
mod name_edit;
pub mod names;
#[cfg(test)]
mod names_pin_tests;
pub mod new_work;
mod new_workspace;
pub mod notify;
pub mod old_install;
pub mod old_rush;
pub mod open_files;
mod opening;
mod other_agent;
mod pane_name;
pub mod peer;
mod picker;
mod profile_roles_ui;
mod profile_view;
pub mod profiles;
pub(crate) mod quick_tabs;
pub mod redraws;
mod restart;
mod restart_claude;
mod restart_window;
pub mod resume_guard;
mod resume_look;
pub(crate) mod resume_notice;
mod resume_once;
pub mod roles;
pub(crate) mod two_tabs;
use profiles::{AuthSource, Binding, ProfileState};
#[cfg(test)]
mod claude_tab_ui_tests;
mod process_page;
#[cfg(test)]
mod process_page_tests;
mod processes;
#[cfg(test)]
mod profile_keys_tests;
pub mod pull_line;
pub mod pull_request;
#[cfg(test)]
mod restart_ui_tests;
pub mod rush_bridge;
mod sample;
pub mod seen;
mod sessions;
pub mod setup_permission;
mod shell_commands;
#[doc(hidden)]
pub mod slow_record;
#[cfg(test)]
mod slow_record_tests;
pub mod sort;
pub mod start_claude;
#[cfg(test)]
mod start_claude_tests;
mod start_claude_view;
mod start_hook;
#[doc(hidden)]
pub mod start_on_show;
mod start_window;
pub mod statusline_tap;
mod stop_check;
mod store;
mod strip;
pub mod sys_metrics;
mod tab_id;
mod tab_input;
mod telemetry_view;
pub mod terminal;
mod threads;
pub mod transport;
mod tty;
mod turn_count;
pub mod turn_over;
mod typed_ahead;
mod unique_names;
pub mod update;
mod update_cli;
#[cfg(test)]
mod update_tests;
mod view;
mod waiting_ids;
mod wake;
mod wanted;
pub mod window_args;
mod window_transport;
pub mod worktree_diff;

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use surface_app::{CloseDecision, Key, Modifiers, Queue, Shortcut};
use surface_platform::Clipboard;
use weave_desktop::{action, Action, Setup, WeaveApp};

use crate::slow_record::part;
use weave_reactive::{effect, signal, ReadSignal, WriteSignal};

/// The Rusterm Preview bundle installs its real executable as rusterm-preview.
/// Resolve the executable once so LaunchServices, daemon children and command
/// symlinks agree on the same storage and IPC namespace, independent of argv[0].
pub fn instance_name() -> &'static str {
    static NAME: std::sync::OnceLock<&str> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        let canonical = exe.as_ref().and_then(|p| p.canonicalize().ok());
        let path = canonical.or(exe);
        let file = path.as_deref().and_then(Path::file_name);
        let preview =
            std::env::var_os(crate::names::var!("HIVE_PREVIEW")).is_some_and(|value| value == "1");
        channel(file.and_then(|name| name.to_str()).unwrap_or(""), preview)
    })
}

/// The name of the data folder for an executable named `file`. The Hive preview
/// launcher runs a `rusterm` beside the installed one, so it has its own.
fn channel(file: &str, hive_preview: bool) -> &'static str {
    match file {
        crate::names::CLI_PREVIEW => crate::names::CLI_PREVIEW,
        _ if hive_preview => crate::names::CLI_HIVE,
        _ => crate::names::CLI,
    }
}

/// Keep an inherited socket from the other channel from redirecting the
/// CLI or a new window. Explicit custom socket paths are still supported.
fn instance_socket(path: PathBuf, kind: &str) -> PathBuf {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let other = if instance_name() == crate::names::CLI_PREVIEW {
        crate::names::CLI
    } else {
        crate::names::CLI_PREVIEW
    };
    if path == Path::new(&format!("/tmp/{other}-{kind}-{uid}.sock")) {
        PathBuf::from(format!("/tmp/{}-{kind}-{uid}.sock", instance_name()))
    } else {
        path
    }
}

/// Records which instance created a tab. `RUSTERM_SOCKET` can be redirected to
/// another instance, where this tab's session ID belongs to someone else.
pub(crate) fn record_tab_owner(env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>) {
    if let Some(socket) = env
        .iter()
        .rev()
        .find(|(k, _)| k == crate::names::var!("SOCKET"))
        .map(|(_, v)| v.clone())
    {
        env.push((crate::names::var!("TAB_SOCKET").into(), socket));
    }
}

/// Whether `target` created the calling tab. Tabs from before this variable
/// existed have no recorded owner and keep their previous behavior.
pub(crate) fn is_tab_owner(target: &Path, var: &str) -> bool {
    match std::env::var_os(var).filter(|v| !v.is_empty()) {
        None => true,
        Some(owner) => {
            let owner = Path::new(&owner);
            owner == target
                || matches!((owner.canonicalize(), target.canonicalize()), (Ok(a), Ok(b)) if a == b)
        }
    }
}

/// Resolves the calling tab identity for a request sent to `socket`.
///
/// - External shell (`RUSTERM_TAB_SOCKET` belongs to another window, or all
///   three tab variables are unset): returns `Ok(None)`.
/// - Calling tab with complete identity: returns `Ok(Some((session_id, profile_id)))`.
/// - Incomplete calling tab identity (missing `RUSTERM_SESSION_ID` and/or
///   `RUSTERM_PROFILE_ID`, or invalid session ID): returns `Err` naming what is
///   missing so commands refuse before any RPC or Git work (`#561`).
pub(crate) fn caller_identity(socket: &Path) -> Result<Option<(u64, String)>, String> {
    if !is_tab_owner(socket, crate::names::var!("TAB_SOCKET")) {
        return Ok(None);
    }
    let has_tab_socket =
        std::env::var_os(crate::names::var!("TAB_SOCKET")).is_some_and(|v| !v.is_empty());
    let session = std::env::var(crate::names::var!("SESSION_ID"))
        .ok()
        .filter(|s| !s.trim().is_empty());
    let profile = std::env::var(crate::names::var!("PROFILE_ID"))
        .ok()
        .filter(|s| !s.trim().is_empty());
    if !has_tab_socket && session.is_none() && profile.is_none() {
        return Ok(None);
    }
    match (session, profile) {
        (Some(id), Some(profile)) => {
            let id = id.parse::<u64>().map_err(|_| "Invalid calling session")?;
            Ok(Some((id, profile)))
        }
        (None, Some(_)) => Err(format!(
            "incomplete calling tab identity: missing {}",
            crate::names::var!("SESSION_ID")
        )),
        (Some(_), None) => Err(format!(
            "incomplete calling tab identity: missing {}",
            crate::names::var!("PROFILE_ID")
        )),
        (None, None) => Err(format!(
            "incomplete calling tab identity: missing {} and {}",
            crate::names::var!("SESSION_ID"),
            crate::names::var!("PROFILE_ID")
        )),
    }
}

pub type SessionId = u64;
use daemon::{DaemonLayout, DaemonStatus, DaemonTabLayout, DaemonWorkspaceLayout};
use daemon_client::DaemonClient;
use deliver::{deliver, Message};
use held_text::{Held, History, TextFor};
pub use look::{fonts, system_fallback_font_paths, FONT_FAMILY};
use new_workspace::{Answer, Form};
use rush_bridge::TelemetrySnapshot;
use sessions::{Sessions, Tab};
pub use sessions::{DEFAULT_UNDO_GRACE, MAX_CLOSED_TABS};
pub use sort::SortOrder;
use start_window::Asked;
pub use start_window::StartWindow;
pub use store::{FeatureFlag, FeatureOverrides, GlobalFeatureFlags};
use store::{Loaded, Saved, SavedDesk, SavedTab, SavedWorkspace, Saver};

/// Source level that determined a tab's effective Auto-Ask value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoNudgeSource {
    Global,
    Profile,
    Workspace,
    Tab,
}

impl AutoNudgeSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Profile => "profile",
            Self::Workspace => "workspace",
            Self::Tab => "tab",
        }
    }
}
use sys_metrics::SystemMetrics;
use terminal::{default_shell, BlockKind, ExitStatus, ProgramStatus, SpawnOptions, State};
use transport::SessionTransport;
use wanted::Switch;

/// Minimum allowed terminal font size in logical pixels.
pub const FONT_SIZE_MIN: f32 = 9.0;
/// Maximum allowed terminal font size in logical pixels.
pub const FONT_SIZE_MAX: f32 = 28.0;
/// Zoom step in logical pixels for `⌘+` / `⌘-`.
pub const FONT_SIZE_STEP: f32 = 1.0;
/// Default terminal font size in logical pixels.
pub const FONT_SIZE_DEFAULT: f32 = look::FONT_SIZE;

fn clamp_font_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(FONT_SIZE_MIN, FONT_SIZE_MAX)
    } else {
        FONT_SIZE_DEFAULT
    }
}

/// What a session is doing now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The agent is working.
    Running,
    /// The agent waits for an answer from the user.
    Waiting,
    /// The agent reported an error via OSC 7501.
    Failed,
    /// The agent finished its task.
    Done,
    /// No agent state, for example a shell at its prompt.
    Idle,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Running => "Running",
            Status::Waiting => "Waiting for reply",
            Status::Failed => "Failed",
            Status::Done => "Done",
            Status::Idle => "Idle",
        }
    }

    /// Whether `⌘J` visits a session in this state.
    pub fn needs_attention(self) -> bool {
        matches!(self, Status::Waiting | Status::Failed)
    }
}

/// The program that runs in a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    Claude,
    Codex,
    Agy,
    Shell,
}

impl Program {
    /// The program that a report names.
    pub(crate) fn from_app(app: Option<&str>) -> Self {
        match app {
            Some("claude-code") => Program::Claude,
            Some("codex" | "codex-cli" | "openai-codex") => Program::Codex,
            Some("agy" | "agy-cli" | "antigravity" | "antigravity-cli") => Program::Agy,
            _ => Program::Shell,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Program::Claude => "claude",
            Program::Codex => "codex",
            Program::Agy => "agy",
            Program::Shell => "shell",
        }
    }
}

/// What a tab with a shell shows: what its program reports, and without a
/// report what is known of the shell.
pub(crate) fn shown_state(
    exit: Option<ExitStatus>,
    report: Option<&ProgramStatus>,
) -> (Program, Status) {
    let Some(report) = report else {
        let ended_well = exit.is_some_and(ExitStatus::success);
        let status = if ended_well {
            Status::Done
        } else {
            Status::Idle
        };
        return (Program::Shell, status);
    };
    let program = Program::from_app(report.app.as_deref());
    let status = match report.state {
        State::Blocked => Status::Waiting,
        State::Error => Status::Failed,
        State::Done => Status::Done,
        State::Working => Status::Running,
        State::Idle => Status::Idle,
    };
    (program, status)
}

pub(crate) fn shown_summary(report: Option<&ProgramStatus>) -> (Option<String>, Option<u8>) {
    let Some(report) = report else {
        return (None, None);
    };
    let title = report
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let msg = report
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let summary = match (title, msg) {
        (Some(t), Some(m)) if t != m => Some(format!("{t} — {m}")),
        (Some(t), _) => Some(t.to_owned()),
        (None, Some(m)) => Some(m.to_owned()),
        (None, None) => None,
    };
    (summary, report.progress)
}

fn parse_saved_status(raw: Option<&str>) -> Status {
    match raw {
        Some("running") => Status::Running,
        Some("waiting") => Status::Waiting,
        Some("done") => Status::Done,
        Some("failed") => Status::Failed,
        Some("idle") | None => Status::Idle,
        Some(_) => Status::Idle,
    }
}

/// The kept tab with this id, in any workspace.
fn kept_tab_by_id<'a>(kept: &'a SavedDesk, id: &str) -> Option<&'a SavedTab> {
    kept.workspaces
        .iter()
        .flat_map(|workspace| workspace.tabs.iter())
        .find(|tab| {
            tab.tab_id
                .as_deref()
                .and_then(tab_id::normalized)
                .as_deref()
                == Some(id)
        })
}

/// The kept tab at `index` of the workspace `name`, when that tab is in
/// `folder`. Only for a daemon that keeps no tab ids.
fn kept_tab_at<'a>(
    kept: &'a SavedDesk,
    name: &str,
    index: usize,
    folder: Option<&Path>,
) -> Option<&'a SavedTab> {
    let workspace = kept.workspaces.iter().find(|w| w.name == name)?;
    let tab = workspace.tabs.get(index)?;
    (tab.folder.as_deref() == folder).then_some(tab)
}

fn kept_workspace<'a>(kept: Option<&'a SavedDesk>, name: &str) -> Option<&'a SavedWorkspace> {
    kept?.workspaces.iter().find(|w| w.name == name)
}

/// Sets the recency of the workspaces and of their tabs from their place in
/// the list, the first being the most recent, so that a Recent sort keeps the
/// list as it is. Then every workspace is pinned and sorted, and the list is
/// the one the window shows. Returns the clock that the next use continues
/// from. Both start paths call this once the list is complete.
fn order_as_listed(workspaces: &mut [Workspace], sort: bool) -> u64 {
    let ws_len = workspaces.len() as u64;
    let mut clock = ws_len;
    for (i, ws) in workspaces.iter_mut().enumerate() {
        let tab_len = ws.sessions.len() as u64;
        for (j, session) in ws.sessions.iter_mut().enumerate() {
            session.last_active_seq = tab_len - j as u64;
        }
        ws.last_active_seq = ws_len - i as u64;
        clock = clock.max(tab_len);
        if sort {
            ws.normalize_pinned();
            ws.apply_tab_sort();
        }
    }
    clock
}

/// The settings of a tab that the file keeps: its pin, its name, its Auto-Ask
/// override and the effort of its conversations. Both start paths apply them, so a setting added to
/// `SavedTab` is added here once.
fn apply_saved_tab_settings(session: &mut Session, saved: &SavedTab) {
    session.pinned = saved.pinned;
    session.session_name = saved
        .session_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    session.former_name = saved
        .former_name
        .clone()
        .or_else(|| session.session_name.clone());
    // Also without a name: the user can have taken it away.
    session.named_here = saved.named_here;
    session.claude_name.clone_from(&saved.claude_name);
    session.features = saved.features;
    session.efforts = effort::listed(&saved.claude_efforts, None);
}

/// The settings of a workspace that the file keeps: its folder for new tabs,
/// its pin, its tab sort, its Auto-Ask override and its designated console tab.
fn apply_saved_workspace_settings(workspace: &mut Workspace, saved: &SavedWorkspace) {
    workspace.folder.clone_from(&saved.folder);
    workspace.pinned = saved.pinned;
    workspace.tab_sort = saved.tab_sort;
    workspace.worktree_layout = saved.worktree_layout;
    workspace.features = saved.features;
    workspace.console_tab_id.clone_from(&saved.console_tab_id);
}

/// Result of resolving a workspace's console tab (#499).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsoleResolution {
    /// A unique live, non-TTY tab in the same workspace and profile.
    Live(SessionId),
    /// Two or more live tabs match `<workspace>:console` while unset.
    Ambiguous,
    /// Designated tab is closed, `not_started`, or a temporary TTY tab.
    Unavailable,
    /// No console is configured and no live `<workspace>:console` exists.
    None,
}

impl ConsoleResolution {
    pub(crate) fn live(self) -> Option<SessionId> {
        match self {
            Self::Live(id) => Some(id),
            _ => None,
        }
    }
}

impl Rusterm {
    /// Resolves the console tab for `(profile_idx, ws_idx)` without guessing,
    /// crossing workspaces/profiles, or starting any tab/program.
    pub(crate) fn resolve_workspace_console(
        &self,
        profile_idx: usize,
        ws_idx: usize,
    ) -> ConsoleResolution {
        let Some(ws) = self
            .profiles
            .get(profile_idx)
            .and_then(|p| p.workspaces.get(ws_idx))
        else {
            return ConsoleResolution::None;
        };
        let is_eligible = |tab: &Session| {
            tab.live
                .filter(|_| tab.exit.is_none() && tab.tty_parent.is_none())
        };
        if let Some(target_id) = ws.console_tab_id.as_deref() {
            return match ws.sessions.iter().find(|tab| tab.tab_id == target_id) {
                Some(tab) => match is_eligible(tab) {
                    Some(id) => ConsoleResolution::Live(id),
                    None => ConsoleResolution::Unavailable,
                },
                None => ConsoleResolution::Unavailable,
            };
        }
        let default_full = format!("{}:console", ws.name);
        let matches: Vec<SessionId> = ws
            .sessions
            .iter()
            .filter(|tab| {
                tab.session_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|name| name == "console" || name == default_full)
            })
            .filter_map(is_eligible)
            .collect();
        match matches.as_slice() {
            [id] => ConsoleResolution::Live(*id),
            [] => ConsoleResolution::None,
            _ => ConsoleResolution::Ambiguous,
        }
    }

    /// Resolves the workspace console for the workspace owning live `session_id`.
    pub(crate) fn workspace_console_for_session(&self, session_id: SessionId) -> ConsoleResolution {
        let Some(profile_idx) = self.owner(session_id) else {
            return ConsoleResolution::None;
        };
        let Some(ws_idx) = self.profiles[profile_idx].workspaces.iter().position(|ws| {
            ws.sessions
                .iter()
                .any(|tab| tab.live == Some(session_id) && tab.exit.is_none())
        }) else {
            return ConsoleResolution::None;
        };
        self.resolve_workspace_console(profile_idx, ws_idx)
    }

    /// Returns the display name of live session `id`, across profiles.
    pub(crate) fn session_display_name(&self, id: SessionId) -> Option<String> {
        for profile in &self.profiles {
            for ws in &profile.workspaces {
                for tab in &ws.sessions {
                    if tab.live == Some(id) {
                        return Some(tab.display_name().to_owned());
                    }
                }
            }
        }
        None
    }
}

/// The settings of the app that the file keeps: the global Auto-Ask setting,
/// the font size, whether the Inspector is open, and section folding.
fn apply_saved_app_settings(rusterm: &mut Rusterm, saved: &Saved) {
    rusterm.features = saved.features;
    rusterm.plain_terminal = saved.plain_terminal;
    rusterm.inspector_open = saved.inspector_open;
    rusterm.inspector_sections =
        process_page::InspectorSections::from_saved(&saved.inspector_sections);
    if let Some(font_size) = saved.font_size {
        rusterm.set_font_size(font_size);
    }
}

/// Sorts the selected profile's workspaces. `selected` must be right before.
fn apply_desk_sort(rusterm: &mut Rusterm, sort: SortOrder) {
    rusterm.workspace_sort = sort;
    rusterm.normalize_pinned_workspaces();
    rusterm.apply_workspace_sort();
}

/// A tab of the file that has no live session yet, with its settings and the
/// state it had. The window shows it, and starts its shell when it is shown.
fn saved_tab_session(saved: &SavedTab, folder: String) -> Session {
    let claude_session_id = saved
        .claude_session_id
        .as_deref()
        .filter(|id| claude_session::is_valid_session_id(id))
        .map(str::to_owned);
    let waiting_claude_session_id = saved
        .waiting_claude_session_id
        .as_deref()
        .filter(|id| claude_session::is_valid_session_id(id))
        .map(str::to_owned);
    let program = if claude_session_id.is_some() {
        Program::Claude
    } else {
        Program::Shell
    };
    let status = parse_saved_status(saved.last_status.as_deref());
    let mut session = Session::new(&folder, None, program, status);
    if let Some(id) = saved.tab_id.as_deref().and_then(tab_id::normalized) {
        session.tab_id = id;
    }
    session.path.clone_from(&saved.folder);
    session.auth_source = saved.auth_source;
    session.read_only_sessions = saved.read_only_sessions.clone();
    session.read_only = if !saved.read_only_sessions.is_empty() {
        let active_claude = claude_session_id
            .as_deref()
            .is_some_and(|id| saved.read_only_sessions.contains(id));
        let active_agy = saved
            .other_agent
            .as_ref()
            .filter(|a| a.kind == other_agent::AGY && a.is_well_formed())
            .is_some_and(|a| {
                saved
                    .read_only_sessions
                    .contains(&agy_resume::key(&a.session_id))
            });
        active_claude || active_agy
    } else {
        saved.read_only
    };
    session.read_only_launch = saved.read_only
        && saved.read_only_sessions.is_empty()
        && claude_session_id.is_none()
        && saved.other_agent.is_none();
    apply_saved_tab_settings(&mut session, saved);
    session.task_summary.clone_from(&saved.task_summary);
    session.resume_pending = saved.resume_pending && claude_session_id.is_some();
    session.own_waits = saved.own_waits && claude_session_id.is_some();
    session.claude_session_id = claude_session_id;
    session.waiting_claude_session_id = waiting_claude_session_id;
    session
        .further_waiting_session_ids
        .clone_from(&saved.further_waiting_session_ids);
    session.tidy_waiting();
    let agent = saved.other_agent.clone();
    session.other_agent = agent.filter(other_agent::AgentSession::is_well_formed);
    session.restored_status_pending = session.status != Status::Idle
        || session.task_summary.is_some()
        || session.claude_session_id.is_some();
    session
}

impl Session {
    /// Whether `id` (a Claude Code session ID) belongs to a read-only launch
    /// in this tab (#515, Rule 7). Falls back to `self.read_only` only for
    /// legacy saves where `read_only_sessions` is empty.
    pub(crate) fn is_claude_read_only(&self, id: &str) -> bool {
        self.read_only_sessions.contains(id)
            || (self.read_only_sessions.is_empty() && self.read_only)
    }

    /// Whether `id` (an `agy` conversation ID) belongs to a read-only launch in
    /// this tab (#515, Rule 7).
    pub(crate) fn is_agy_read_only(&self, id: &str) -> bool {
        self.read_only_sessions.contains(&agy_resume::key(id))
            || (self.read_only_sessions.is_empty() && self.read_only)
    }

    /// Takes what a look at the processes of the tab said of its `agy`.
    pub(crate) fn see_agent(
        &mut self,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        look: &agy_scan::Look,
    ) {
        // The end of the shell is no end of what ran in it.
        if exit.is_some() {
            return;
        }
        // The `agy` that Rusterm started is there: its end, or a lock that
        // does not come, forgets nothing.
        if matches!(look, agy_scan::Look::Conversation(_) | agy_scan::Look::Gone) {
            if let Some(agent) = &mut self.other_agent {
                agent.asked = false;
            }
        }
        let held = self.other_agent.as_ref();
        let ours = held.is_none_or(|held| held.kind == other_agent::AGY);
        let app = report.and_then(|report| report.app.as_deref());
        match look {
            agy_scan::Look::Conversation(id) if Program::from_app(app) == Program::Agy => {
                let key = agy_resume::key(id);
                if self.read_only_launch {
                    self.read_only_sessions.insert(key);
                    self.read_only_launch = false;
                    self.read_only = true;
                } else {
                    self.read_only = self.read_only_sessions.contains(&key);
                }
                self.other_agent = Some(other_agent::AgentSession::agy(id));
            }
            agy_scan::Look::Stopped(id) if ours => {
                self.other_agent = Some(other_agent::AgentSession::agy(id));
            }
            // Used by the person in the new shell, and not on the one that the
            // tab came back with.
            agy_scan::Look::Running
                if ours
                    && !held.is_some_and(|held| held.asked)
                    && Program::from_app(app) == Program::Agy
                    && held.is_some_and(|held| held.waits) =>
            {
                self.other_agent = None;
                if !self.read_only_launch && self.claude_session_id.is_none() {
                    self.read_only = false;
                }
            }
            agy_scan::Look::Fresh if ours => {
                self.other_agent = None;
                if !self.read_only_launch && self.claude_session_id.is_none() {
                    self.read_only = false;
                }
            }
            agy_scan::Look::Gone if ours && !held.is_some_and(|held| held.waits) => {
                self.other_agent = None;
                if !self.read_only_launch && self.claude_session_id.is_none() {
                    self.read_only = false;
                }
            }
            _ => {}
        }
    }
}

fn apply_started_session(slot: &mut Session, started: Session) {
    slot.live = started.live;
    // No `agy` is in a new shell yet.
    if let Some(agent) = &mut slot.other_agent {
        agent.waits = true;
        agent.asked = false;
    }
    slot.folder = started.folder;
    slot.path = started.path;
    slot.branch = started.branch;
    slot.exit = started.exit;
    slot.fallback_dismissed = false;
    slot.exit_dismissed = false;
    slot.reported = false;
    slot.status_since = None;
}

struct SessionUpdate {
    exit: Option<ExitStatus>,
    program: Program,
    status: Status,
    block_kind: Option<BlockKind>,
    task_title: Option<String>,
    task_message: Option<String>,
    task_summary: Option<String>,
    progress: Option<u8>,
    subtasks: usize,
    claude_session_id: Option<String>,
    session_name: Option<String>,
    restored_status_pending: bool,
    reported: bool,
}

/// Takes what `next` says of the report, before the status of `session`
/// changes: the time starts again only when the state is another one.
impl SessionUpdate {
    /// Shows all of it but the conversation.
    fn show_in(self, session: &mut Session, now: Instant) {
        restart_status_clock(session, &self, now);
        session.exit = self.exit;
        session.program = self.program;
        // If a read-only Codex launch exits back to shell (or another agent starts),
        // clear `read_only_launch` so a hand-started Claude/agy never inherits it.
        if session.read_only_launch
            && session.read_only_agent == Some(crate::agent_catalog::AgentKind::Codex)
        {
            if session.program == Program::Codex {
                session.read_only_saw_agent = true;
            } else if session.read_only_saw_agent
                || matches!(session.program, Program::Claude | Program::Agy)
            {
                session.read_only_launch = false;
                session.read_only_agent = None;
                session.read_only_saw_agent = false;
                session.read_only = false;
            }
        }
        session.status = self.status;
        session.block_kind = self.block_kind;
        session.task_title = self.task_title;
        session.task_message = self.task_message;
        session.task_summary = self.task_summary;
        session.progress = self.progress;
        session.subtasks = self.subtasks;
        session.restored_status_pending = self.restored_status_pending;
    }
}

fn restart_status_clock(session: &mut Session, next: &SessionUpdate, now: Instant) {
    if !next.reported {
        session.status_since = None;
    } else if !session.reported || session.status != next.status || session.exit != next.exit {
        session.status_since = Some(now);
    }
    session.reported = next.reported;
}

/// The conversation that a tab holds after a look at it, before the one that
/// it waits for is looked at.
pub(crate) struct HeldClaude {
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    /// What Claude Code was last seen to call itself in the pane.
    pub(crate) seen: Option<pane_name::ClaudeName>,
    pub(crate) resume_pending: bool,
}

/// `reports` says whether the program that reports is Claude Code.
pub(crate) fn resolved_claude(
    session: &Session,
    ended: bool,
    reports: Option<bool>,
    detected: Option<&ClaudeSessionInfo>,
) -> HeldClaude {
    if let Some(info) = detected {
        if info.inner {
            return HeldClaude {
                id: session.claude_session_id.clone(),
                name: session.session_name.clone(),
                seen: session.claude_name.clone(),
                resume_pending: session.resume_pending,
            };
        }
        let (name, seen) = pane_name::follow(
            session.session_name.as_deref(),
            session.named_here,
            session.claude_session_id.as_deref(),
            session.claude_name.as_ref(),
            &info.id,
            info.name.as_deref(),
            info.name_source(),
        );
        return HeldClaude {
            id: Some(info.id.clone()),
            name,
            seen,
            resume_pending: false,
        };
    }
    let resume_pending = session.resume_pending && !ended && reports != Some(true);
    let stays = !ended && (resume_pending || reports.is_some());
    let had_one = session.claude_session_id.is_some();
    HeldClaude {
        id: session.claude_session_id.clone().filter(|_| stays),
        // Only a conversation that the tab held can have ended: a look also
        // tells a tab that never had one that no Claude runs there.
        // A name that Rusterm gave is the pane's, whatever runs in it.
        name: (session.session_name.clone())
            .filter(|_| session.named_here || stays || !ended && !had_one),
        seen: session.claude_name.clone(),
        resume_pending,
    }
}

fn resolved_session_update(
    session: &Session,
    exit: Option<ExitStatus>,
    report: Option<&ProgramStatus>,
    detected_claude: Option<&ClaudeSessionInfo>,
) -> SessionUpdate {
    let detected_claude_id = detected_claude.map(|info| info.id.as_str());
    let reports_claude = report.map(|r| r.app.as_deref() == Some("claude-code"));
    let resume_pending = session.resume_pending
        && detected_claude_id.is_none()
        && reports_claude != Some(true)
        && exit.is_none();
    let claude_exited = session.claude_session_id.is_some()
        && !resume_pending
        && detected_claude_id.is_none()
        && report.is_none();
    let preserve_restored_status =
        session.restored_status_pending && exit.is_none() && report.is_none() && !claude_exited;

    let (program, status, block_kind, task_title, task_message, task_summary, progress, subtasks) =
        if preserve_restored_status {
            (
                session.program,
                session.status,
                session.block_kind,
                session.task_title.clone(),
                session.task_message.clone(),
                session.task_summary.clone(),
                session.progress,
                session.subtasks,
            )
        } else {
            let (mut program, status) = shown_state(exit, report);
            if report.is_none() && exit.is_none() && detected_claude_id.is_some() {
                program = Program::Claude;
            }
            let (task_summary, progress) = shown_summary(report);
            let block_kind = report.and_then(|r| r.kind);
            let task_title = report
                .and_then(|r| r.title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let task_message = report
                .and_then(|r| r.message.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let subtasks = report.map_or(0, |r| r.subtasks);
            (
                program,
                status,
                block_kind,
                task_title,
                task_message,
                task_summary,
                progress,
                subtasks,
            )
        };
    let claude = resolved_claude(session, exit.is_some(), reports_claude, detected_claude);

    SessionUpdate {
        exit,
        program,
        status,
        block_kind,
        task_title,
        task_message,
        task_summary,
        progress,
        subtasks,
        claude_session_id: claude.id,
        session_name: claude.name,
        restored_status_pending: preserve_restored_status,
        reported: report.is_some(),
    }
}

/// One tab: a working folder and the program that runs in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    /// A question of its agent waits in this window, so it waits for the user.
    pub(crate) asking: bool,
    /// A question of this tab is currently answered in the workspace console
    /// (not locally), so an agent-reported `Status::Waiting` must not be
    /// double-counted (#499).
    pub(crate) forwarded_waiting: bool,
    pub auth_source: AuthSource,
    /// The id that stays the same across restarts (`RUSTERM_TAB_ID`).
    tab_id: String,
    /// The working folder, as shown to the user.
    pub folder: String,
    /// The git branch of the folder. `None` when it is not a git checkout.
    pub branch: Option<String>,
    pub program: Program,
    pub status: Status,
    /// Current OSC 7501 block kind (`permission`, `question`, `auth`), when reported.
    pub block_kind: Option<BlockKind>,
    /// Current OSC 7501 task title, when reported.
    pub task_title: Option<String>,
    /// Current OSC 7501 detail message, when reported.
    pub task_message: Option<String>,
    /// Current OSC 7501 task summary (`title` / `msg`), when reported.
    pub task_summary: Option<String>,
    /// Current OSC 7501 progress percentage (`0..=100`), when reported.
    pub progress: Option<u8>,
    /// Number of active OSC 7501 sub-task records.
    pub subtasks: usize,
    /// Whether the program sends OSC 7501 reports. Without one the Inspector
    /// shows no state.
    pub reported: bool,
    /// Since when `status` is what it is. `None` without a report.
    pub status_since: Option<Instant>,
    /// Inline notice shown when Rusterm auto-nudged this Claude Code tab (#36).
    pub auto_nudge_notice: Option<auto_nudge::AutoNudgeNotice>,
    /// Whether this tab's active agent runs read-only (`--role reviewer`, #515).
    pub read_only: bool,
    /// True right after `tab.open(..., read_only: true)` until the tab sees its
    /// first conversation ID and binds it into `read_only_sessions` (#515 Rule 7).
    pub(crate) read_only_launch: bool,
    /// Which agent owns `read_only_launch` (so exiting Codex clears it).
    pub(crate) read_only_agent: Option<crate::agent_catalog::AgentKind>,
    /// True once `read_only_agent` has been observed running in this tab.
    pub(crate) read_only_saw_agent: bool,
    /// Conversation IDs belonging to read-only launches in this tab (Claude IDs
    /// or `agy:<id>` keys, #515 Rule 7). Hand-started conversations are not added.
    pub read_only_sessions: std::collections::BTreeSet<String>,
    /// Per-tab feature flag overrides (all default to `Inherit`).
    pub features: FeatureOverrides,
    /// How the program of the session ended.
    pub exit: Option<ExitStatus>,
    /// Whether this tab is pinned to the left of the tab strip.
    pub pinned: bool,
    /// Monotonic sequence number of this tab's most recent activity (select, open, status change).
    pub last_active_seq: u64,
    /// Active or restored Claude Code session ID for this tab, if any.
    pub claude_session_id: Option<String>,
    /// A conversation that was not resumed because it may still run. It is
    /// kept until the tab takes it up.
    pub waiting_claude_session_id: Option<String>,
    /// More such conversations, behind that one, the newest first (#289).
    pub further_waiting_session_ids: Vec<String>,
    /// The conversation of another agent than Claude Code (#412).
    pub other_agent: Option<other_agent::AgentSession>,
    /// The tab's own conversation was not resumed, and not seen since, while
    /// it waits for another one too. For this run.
    own_waits: bool,
    /// The conversation that the tab took up while its profile was not seen
    /// signed in: it waits again when its Claude ends before that. Another one
    /// of the tab waits meanwhile. For this run.
    taken_up_early: Option<String>,
    /// What the Claude in the tab was told to resume, once that was counted:
    /// after a `/resume` or `/clear` it says nothing any more. For this run.
    counted_resume: Option<String>,
    /// What was seen in the tab and waits for its transcripts. For this run.
    changes: resume_look::Changes,
    /// Active or restored Claude Code / user session name (e.g. from `/rename`), if any.
    pub session_name: Option<String>,
    /// The last session name the tab had, for Start Claude.
    former_name: Option<String>,
    /// Rusterm named the pane, so the name stays with it (`pane_name.rs`).
    named_here: bool,
    claude_name: Option<pane_name::ClaudeName>,
    /// The last known effort of each conversation that the tab holds (#384).
    efforts: effort::Efforts,
    /// Only temporary interactive PTYs have a parent. Never persist them.
    tty_parent: Option<SessionId>,
    /// True while an auto-resumed `claude --resume <id>` is booting on startup,
    /// preventing early shell output from clearing `claude_session_id`.
    resume_pending: bool,
    /// The number of the start that is on its way, until the first screen of
    /// the shell. For this run.
    starting: Option<start_on_show::Starting>,
    /// The status of the last run, while the tab has not started. The file
    /// keeps it.
    parked_status: Option<Status>,
    /// True while restored `status` / `task_summary` / `program` await the
    /// first live OSC 7501 report or process exit to supersede them.
    restored_status_pending: bool,
    /// The user closed the notice about the fallback shell.
    fallback_dismissed: bool,
    /// The user closed the notice about the exit.
    exit_dismissed: bool,
    /// Names the running program behind the tab. `None` for sample data, and
    /// for a tab that was not shown since the start: it has no shell yet.
    live: Option<SessionId>,
    /// `folder` as the system names it, which is what is kept. `None` for
    /// sample data and for the folder of the launch.
    path: Option<PathBuf>,
}

impl Session {
    /// The state that the window shows. A question that waits here comes before
    /// what the program reports, and `status` keeps that report.
    /// Whether the program itself reports a permission or sign-in block that
    /// remains actionable even while a regular question is forwarded elsewhere.
    pub(crate) fn has_independent_wait(&self) -> bool {
        self.status == Status::Waiting
            && matches!(
                self.block_kind,
                Some(BlockKind::Permission | BlockKind::Auth)
            )
    }

    pub(crate) fn shown_status(&self) -> Status {
        match self.asking {
            true => Status::Waiting,
            false
                if self.forwarded_waiting
                    && self.status == Status::Waiting
                    && !self.has_independent_wait() =>
            {
                Status::Running
            }
            false => self.status,
        }
    }

    pub fn new(folder: &str, branch: Option<&str>, program: Program, status: Status) -> Self {
        Self {
            auth_source: AuthSource::Native,
            tab_id: tab_id::new(),
            asking: false,
            forwarded_waiting: false,
            folder: folder.to_owned(),
            branch: branch.map(str::to_owned),
            program,
            status,
            block_kind: None,
            task_title: None,
            task_message: None,
            task_summary: None,
            progress: None,
            subtasks: 0,
            reported: false,
            status_since: None,
            auto_nudge_notice: None,
            read_only: false,
            read_only_launch: false,
            read_only_agent: None,
            read_only_saw_agent: false,
            read_only_sessions: Default::default(),
            features: FeatureOverrides::default(),
            exit: None,
            pinned: false,
            last_active_seq: 0,
            claude_session_id: None,
            waiting_claude_session_id: None,
            further_waiting_session_ids: Vec::new(),
            other_agent: None,
            own_waits: false,
            taken_up_early: None,
            counted_resume: None,
            changes: Default::default(),
            session_name: None,
            former_name: None,
            named_here: false,
            claude_name: None,
            efforts: Default::default(),
            tty_parent: None,
            resume_pending: false,
            starting: None,
            parked_status: None,
            restored_status_pending: false,
            fallback_dismissed: false,
            exit_dismissed: false,
            live: None,
            path: None,
        }
    }

    /// The id of the tab that stays the same across restarts.
    pub fn tab_id(&self) -> &str {
        &self.tab_id
    }

    /// A temporary interactive tab.
    pub(crate) fn is_temporary(&self) -> bool {
        self.tty_parent.is_some()
    }

    /// Whether Rusterm named the pane (`pane_name.rs`).
    pub(crate) fn is_named(&self) -> bool {
        self.named_here
    }

    /// The tab title: the last part of the folder path.
    pub fn name(&self) -> &str {
        let trimmed = self.folder.trim_end_matches('/');
        match trimmed.rsplit('/').next() {
            Some(last) if !last.is_empty() => last,
            _ => &self.folder,
        }
    }

    /// Preferred display title: `session_name` when non-empty, else [`Session::name`].
    pub fn display_name(&self) -> &str {
        self.session_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.name())
    }
}

/// Names a workspace while the window runs, whatever it is renamed to and
/// wherever it moves. It is not saved and never leaves the window. Two
/// workspaces that say the same are equal, whatever their keys are.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkspaceKey(u64);

impl WorkspaceKey {
    fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    pub(crate) fn number(self) -> u64 {
        self.0
    }
}

impl PartialEq for WorkspaceKey {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for WorkspaceKey {}

/// A group of sessions with a name the user chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub(crate) key: WorkspaceKey,
    pub worktree_layout: discover::WorktreeLayout,
    pub name: String,
    pub sessions: Vec<Session>,
    /// The tab shown when this workspace is selected.
    pub selected: usize,
    /// Where new tabs start. `None` is the folder of the launch.
    pub folder: Option<PathBuf>,
    /// Whether this workspace is pinned to the top of the sidebar.
    pub pinned: bool,
    /// Ordering mode for the unpinned tabs in this workspace.
    pub tab_sort: SortOrder,
    /// Per-workspace feature flag overrides (all default to `Inherit`).
    pub features: FeatureOverrides,
    /// Stable `tab_id` of this workspace's designated console tab (#499).
    pub console_tab_id: Option<String>,
    /// Monotonic sequence number of this workspace's most recent activity.
    pub last_active_seq: u64,
}

impl Workspace {
    pub fn new(name: &str, sessions: Vec<Session>) -> Self {
        Self {
            key: WorkspaceKey::next(),
            name: name.to_owned(),
            worktree_layout: Default::default(),
            sessions,
            selected: 0,
            folder: None,
            pinned: false,
            tab_sort: SortOrder::Manual,
            features: FeatureOverrides::default(),
            console_tab_id: None,
            last_active_seq: 0,
        }
    }

    pub fn count(&self, status: Status) -> usize {
        let is = |s: &&Session| s.shown_status() == status;
        self.sessions.iter().filter(is).count()
    }

    pub fn current(&self) -> Option<&Session> {
        self.sessions.get(self.selected)
    }

    pub fn current_mut(&mut self) -> Option<&mut Session> {
        self.sessions.get_mut(self.selected)
    }

    /// Number of non-exited sessions currently running or waiting for reply.
    pub fn active_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| {
                s.exit.is_none() && matches!(s.shown_status(), Status::Running | Status::Waiting)
            })
            .count()
    }

    /// Number of pinned tabs at the front of `sessions`.
    pub fn pinned_count(&self) -> usize {
        self.sessions.iter().take_while(|s| s.pinned).count()
    }

    fn persistent_tabs(&self) -> impl Iterator<Item = &Session> {
        self.sessions.iter().filter(|s| s.tty_parent.is_none())
    }

    fn persistent_selection(&self) -> usize {
        let target = self
            .current()
            .and_then(|s| s.tty_parent)
            .and_then(|id| self.sessions.iter().position(|s| s.live == Some(id)))
            .unwrap_or(self.selected);
        self.sessions
            .iter()
            .take(target)
            .filter(|s| s.tty_parent.is_none())
            .count()
    }

    /// Pins or unpins the tab at `index`, moving it into the pinned/unpinned
    /// partition while keeping `self.selected` tracking the same tab.
    /// Returns the tab's new index, or `None` if `index` is out of range.
    pub fn set_pinned(&mut self, index: usize, pinned: bool) -> Option<usize> {
        if index >= self.sessions.len() || self.sessions[index].tty_parent.is_some() {
            return None;
        }
        if self.sessions[index].pinned == pinned {
            return Some(index);
        }
        let pinned_count = self.pinned_count();
        let target = if pinned {
            pinned_count
        } else {
            pinned_count.saturating_sub(1)
        };
        let mut session = self.sessions.remove(index);
        session.pinned = pinned;
        let target = target.min(self.sessions.len());
        self.sessions.insert(target, session);
        if self.selected == index {
            self.selected = target;
        } else if index < target && self.selected > index && self.selected <= target {
            self.selected -= 1;
        } else if target < index && self.selected >= target && self.selected < index {
            self.selected += 1;
        }
        if !pinned && self.tab_sort != SortOrder::Manual {
            self.apply_tab_sort_tracking(Some(target))
        } else {
            Some(target)
        }
    }

    /// Whether the tab at `index` can move by `delta` while staying strictly
    /// inside its own partition (pinned `0..pinned_count` or unpinned
    /// `pinned_count..len`).
    pub fn can_move_session(&self, index: usize, delta: isize) -> bool {
        if index >= self.sessions.len() || delta == 0 {
            return false;
        }
        let pinned_count = self.pinned_count();
        let (zone_start, zone_end) = if index < pinned_count {
            (0, pinned_count)
        } else {
            (pinned_count, self.sessions.len())
        };
        index
            .checked_add_signed(delta)
            .is_some_and(|target| target >= zone_start && target < zone_end)
    }

    /// Moves the tab at `index` by `delta` strictly within its own partition
    /// (pinned or unpinned) while keeping `self.selected` on the same tab.
    /// Moving an unpinned tab while `tab_sort != Manual` switches `tab_sort`
    /// back to `Manual` starting from the current order.
    pub fn move_session(&mut self, index: usize, delta: isize) -> bool {
        if !self.can_move_session(index, delta) {
            return false;
        }
        let pinned_count = self.pinned_count();
        let target = index
            .checked_add_signed(delta)
            .expect("bounds verified by can_move_session");
        let session = self.sessions.remove(index);
        self.sessions.insert(target, session);
        if self.selected == index {
            self.selected = target;
        } else if index < target && self.selected > index && self.selected <= target {
            self.selected -= 1;
        } else if target < index && self.selected >= target && self.selected < index {
            self.selected += 1;
        }
        if index >= pinned_count && self.tab_sort != SortOrder::Manual {
            self.tab_sort = SortOrder::Manual;
        }
        true
    }

    /// Stably sorts the unpinned tab partition (`pinned_count..`) according to
    /// `self.tab_sort`, leaving pinned tabs in manual order and tracking
    /// `self.selected` by identity so the active tab never jumps.
    pub fn apply_tab_sort(&mut self) {
        self.apply_tab_sort_tracking(None);
    }

    fn apply_tab_sort_tracking(&mut self, tracked: Option<usize>) -> Option<usize> {
        if self.tab_sort == SortOrder::Manual {
            return tracked;
        }
        let pinned = self.pinned_count();
        let unpinned_len = self.sessions.len().saturating_sub(pinned);
        if unpinned_len <= 1 {
            return tracked;
        }
        let mut order: Vec<usize> = (pinned..self.sessions.len()).collect();
        order.sort_by(|&a, &b| {
            compare_sessions(&self.sessions[a], &self.sessions[b], self.tab_sort)
        });
        if order
            .iter()
            .enumerate()
            .all(|(offset, &idx)| idx == pinned + offset)
        {
            return tracked;
        }
        let mut tail: Vec<Option<Session>> = self.sessions.drain(pinned..).map(Some).collect();
        let mut next_selected = self.selected;
        let mut next_tracked = tracked;
        for (offset, old_idx) in order.into_iter().enumerate() {
            let new_idx = pinned + offset;
            if self.selected == old_idx {
                next_selected = new_idx;
            }
            if tracked == Some(old_idx) {
                next_tracked = Some(new_idx);
            }
            let session = tail[old_idx - pinned]
                .take()
                .expect("unique unpinned index");
            self.sessions.push(session);
        }
        self.selected = next_selected;
        next_tracked
    }

    /// Ensures all pinned sessions precede unpinned sessions while preserving
    /// relative order within each group and keeping `selected` on the same tab.
    pub fn normalize_pinned(&mut self) {
        if self.sessions.is_empty() {
            self.selected = 0;
            return;
        }
        let selected = self.selected.min(self.sessions.len() - 1);
        let pinned_total = self.sessions.iter().filter(|s| s.pinned).count();
        let mut pinned = Vec::with_capacity(pinned_total);
        let mut unpinned = Vec::with_capacity(self.sessions.len() - pinned_total);
        let mut next_selected = 0;
        for (i, session) in self.sessions.drain(..).enumerate() {
            if session.pinned {
                if i == selected {
                    next_selected = pinned.len();
                }
                pinned.push(session);
            } else {
                if i == selected {
                    next_selected = pinned_total + unpinned.len();
                }
                unpinned.push(session);
            }
        }
        pinned.extend(unpinned);
        self.sessions = pinned;
        self.selected = next_selected;
    }
}

fn compare_sessions(a: &Session, b: &Session, order: SortOrder) -> Ordering {
    match order {
        SortOrder::Manual => Ordering::Equal,
        SortOrder::Status => sort::status_rank(a.shown_status())
            .cmp(&sort::status_rank(b.shown_status()))
            .then_with(|| sort::natural_cmp(a.display_name(), b.display_name())),
        SortOrder::Name => sort::natural_cmp(a.display_name(), b.display_name()),
        SortOrder::Recent => b
            .last_active_seq
            .cmp(&a.last_active_seq)
            .then_with(|| sort::natural_cmp(a.display_name(), b.display_name())),
    }
}

fn compare_workspaces(a: &Workspace, b: &Workspace, order: SortOrder) -> Ordering {
    match order {
        SortOrder::Manual => Ordering::Equal,
        SortOrder::Status => {
            let key = |w: &Workspace| {
                (
                    w.count(Status::Failed),
                    w.count(Status::Waiting),
                    w.count(Status::Running),
                    w.count(Status::Done),
                )
            };
            key(b)
                .cmp(&key(a))
                .then_with(|| sort::natural_cmp(&a.name, &b.name))
        }
        SortOrder::Name => sort::natural_cmp(&a.name, &b.name),
        SortOrder::Recent => b
            .last_active_seq
            .cmp(&a.last_active_seq)
            .then_with(|| sort::natural_cmp(&a.name, &b.name)),
    }
}

/// State of the right-click context menu for a tab while it is open.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TabContextMenu {
    pub index: usize,
    pub position: (f32, f32),
}

/// State of the right-click context menu for a workspace row while it is open.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WorkspaceContextMenu {
    pub index: usize,
    pub position: (f32, f32),
}

/// Snapshot of a recently closed tab kept for `⌘⇧T` / `tab.reopen`.
///
/// While within `undo_grace`, the backing PTY stays parked inside [`Sessions`]
/// for instant Tier 1 revival. Once expired or hard-closed, the entry remains
/// as a Tier 2 tombstone preserving folder, `claude_session_id`, and
/// `session_name` for cold reopen + auto-resume.
#[derive(Clone, Debug)]
pub struct ClosedTab {
    pub workspace_name: String,
    pub workspace_folder: Option<PathBuf>,
    pub tab_index: usize,
    pub session: Session,
    pub closed_at: Instant,
}

/// The tab ids of a window that attaches, each with the terminal of its tab.
#[derive(Default)]
struct TabNames(std::collections::HashMap<String, Option<SessionId>>);

impl TabNames {
    /// A tab id names one tab: the first one keeps it, and the next one gets a
    /// new one.
    fn give(&mut self, tab: &mut Session) {
        if let Some(first) = self.0.get(&tab.tab_id) {
            let number = |id: Option<SessionId>| id.map_or("none".to_owned(), |id| id.to_string());
            eprintln!(
                "{CLI}: terminal {} has the tab id {} of another tab (terminal {}); \
                 it is shown as a tab with a new id",
                number(tab.live),
                tab.tab_id,
                number(*first)
            );
            tab.tab_id = tab_id::new();
        }
        self.0.insert(tab.tab_id.clone(), tab.live);
    }
}

/// State of the Material 3 Quit Choice Dialog (`⌘Q` / window close).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuitDialog {
    pub live_sessions: usize,
    pub daemon_connected: bool,
    pub daemon_pid: Option<u32>,
}

pub struct Rusterm {
    /// The questions of agents that wait for an answer here (#466).
    pub(crate) asks: ask::window::Asks,
    /// The closed tabs that are on their way back.
    reopening: Vec<Reopened>,
    hive: Option<hive_view::Panel>,
    hive_link: Option<hive_view::Link>,
    panel: profile_view::Panel,
    profiles: Vec<ProfileState>,
    profile_index: usize,
    /// The "New workspace" / "Workspace settings" dialog, while it is open.
    form: Option<Form>,
    /// The `⌘⌥T` Quick Tab Picker dialog, while it is open.
    pub(crate) quick_tab_picker: Option<QuickTabPicker>,
    /// Workspace index waiting for close confirmation (has active sessions).
    pub(crate) close_confirm: Option<usize>,
    /// Whether the App Settings dialog (`⌘,`) is open.
    pub app_settings_open: bool,
    /// The settings dialog shows the page of Auto-Ask (#468).
    pub judge_settings: bool,
    /// The settings of the login keep the judge out, as the page says.
    pub(crate) judge_gateway: bool,
    /// The result is transient. Sample windows never launch a version probe.
    rush_version: build_info::Rush,
    rush_query: u64,
    rush_results: Option<weave_desktop::Sender<(u64, build_info::Rush)>>,
    /// What waits for its transcript to be watched, without a window thread.
    pub(crate) pending_resume: Vec<resume_once::Pending>,
    /// The tabs that start, and those that wait for it.
    pub(crate) starts: start_on_show::Starts,
    pub(crate) awaited: held_text::Awaited,
    pub(crate) msg_queue: msg_queue::MsgQueue,
    pub(crate) expanded_queued_msgs: std::collections::HashSet<u64>,
    pub(crate) refusals: held_text::Refusals,
    /// Why a tab did not resume its conversation, by tab id. For this run.
    pub(crate) notices: std::collections::HashMap<String, resume_notice::Notice>,
    /// The notices of a conversation in two tabs that the X has closed, by the
    /// id of the tab. Reading the view drops those that have changed.
    pub(crate) two_tabs_hidden:
        std::cell::RefCell<std::collections::HashMap<String, two_tabs::Hidden>>,
    /// The conversations that a tab resumes just now.
    pub(crate) typed: resume_notice::Typed,
    pub(crate) notice_tx: Option<resume_notice::Answers>,
    /// The tabs with a conversation of Claude Code and one of `agy` that take
    /// the one of `agy`, as the last question of "Stop all" asked.
    pub(crate) agy_taken: std::collections::HashSet<String>,
    /// The tabs whose conversation is asked about.
    pub(crate) looks: resume_look::Looks,
    /// The custom profiles that were seen signed in.
    pub(crate) signed_in: std::collections::HashSet<String>,
    /// Where what was watched comes back to the window.
    pub(crate) resume_tx:
        Option<weave_desktop::Sender<Vec<(resume_once::Pending, resume_once::Found)>>>,
    /// Where the check of a profile's sign-in answers, and what was asked.
    sign_in_tx: Option<weave_desktop::Sender<(String, bool)>>,
    /// The profiles that were asked about their sign-in: `None` while the
    /// answer is out, else when it was no.
    sign_in_asked: std::collections::HashMap<String, Option<Instant>>,
    /// Whether the Tab Settings dialog is open.
    pub tab_settings_open: bool,
    /// The name field that is open (`name_edit.rs`).
    name_edit: Option<name_edit::NameEdit>,
    /// The tab of Tab settings, by its `tab_id`.
    tab_settings_for: Option<String>,
    presses: std::rc::Rc<name_edit::Presses>,
    /// The Material 3 Quit Choice Dialog, while it is open.
    pub(crate) quit_dialog: Option<QuitDialog>,
    /// The installed build the update notice offers, while it is open.
    pub(crate) update_build: Option<String>,
    /// Whether that build needs every tab in rustermd to stop first.
    pub(crate) update_needs_stop: bool,
    /// The question a restart asks, while it is open.
    pub(crate) restart_ask: Option<stop_check::Ask>,
    /// Why the last restart did not finish, until the user dismisses it.
    pub(crate) restart_error: Option<String>,
    /// The report of the move, until the user presses "Show my tabs".
    pub(crate) arrived: Option<move_view::Arrived>,
    /// When the old tabs ended, for the first resume after the move.
    pub(crate) holders_gone: Option<std::time::SystemTime>,
    /// True once the user confirmed quitting via the Quit Choice Dialog.
    quit_confirmed: bool,
    /// Whether this window is connected to a live `rustermd` background daemon.
    pub daemon_connected: bool,
    /// PID of the connected `rustermd` daemon, if any.
    pub daemon_pid: Option<u32>,
    /// The size of the window.
    window: (f32, f32),
    /// Counts what the user did to show a tab.
    moves: u64,
    /// Active `(left, right)` edge fades on `#tabs`, derived from Surface geometry.
    strip_fade: (bool, bool),
    /// Measured layout heights for the pinned `Questions` card inside the Inspector.
    ask_layout: inspector::AskLayoutMetrics,
    /// Controller connecting `#tabs` scroll requests and Surface geometry reports.
    strip_ctl: StripController,
    /// The list of all tabs is open.
    tab_list: bool,
    /// The right-click context menu for a tab, while it is open.
    pub(crate) tab_menu: Option<TabContextMenu>,
    /// The right-click context menu for a workspace row, while it is open.
    pub(crate) workspace_menu: Option<WorkspaceContextMenu>,
    /// The sidebar workspace sort popover menu is open.
    pub(crate) workspace_sort_menu: bool,
    /// Monotonic counter bumped on workspace/tab selection, creation, and status changes.
    activity_clock: u64,
    /// The "Go to tab" (`⌘P`) modal, while it is open.
    picker: Option<picker::Picker>,
    /// Latest snapshot from `rush --daemon` (or sample data in `--sample`).
    pub telemetry: Option<TelemetrySnapshot>,
    wanted: wanted::Wanted,
    /// Latest native macOS host + per-session resource snapshot.
    pub sys_metrics: Option<SystemMetrics>,
    /// Whether the Telemetry & Gate Control panel is open.
    history_minutes: u64,
    history: serde_json::Value,
    pub telemetry_open: bool,
    /// Whether the user has the Tab Inspector open. A narrow window hides it
    /// and keeps this.
    pub inspector_open: bool,
    /// Whether the temporary narrow overlay Inspector is currently open
    /// (transient, never persisted).
    pub(crate) inspector_overlay_open: bool,
    /// Transient state and cached history for the Inspector `Messages` section (#539 PR 2).
    messages_panel: messages_view::MessagesPanelState,
    /// Ordered folding state of the Inspector sections, shared across all
    /// tabs and profiles (#539).
    inspector_sections: process_page::InspectorSections,
    /// Active drag state for reordering Inspector sections (#539 PR 3).
    inspector_section_drag: Option<process_page::SectionDrag>,
    /// Retained pointer drag session scoped to the shown `(tab_id, pin_key)`
    /// so any tab, workspace, profile, or pin change invalidates pending gestures.
    section_drag_session: std::cell::RefCell<process_page::SectionDragSession>,
    /// Per-tab transient fold overrides while a waiting question is pinned.
    inspector_pin_overrides: std::collections::HashMap<String, process_page::PinOverride>,
    /// The changed files of the folders that the Inspector showed.
    changes: std::collections::HashMap<PathBuf, inspector::Changes>,
    /// What Claude Code used, of the tabs that run it in the shown workspace.
    context: context_usage::Found,
    shell_panel: start_claude::ShellPanel,
    /// The pull request answer of the tab that the Inspector shows.
    pull_line: Option<pull_line::Line>,
    /// What the time is, for the status line.
    clock: Rc<dyn Fn() -> Instant>,
    /// Whether `workspace-filter` currently holds keyboard focus (set on filter
    /// press/input, cleared on tab/workspace/terminal focus so Esc/Cancel restores it).
    filter_focused: Cell<bool>,
    /// Row scroll offset into `telemetry.top_forms` for fixed-slot virtualization.
    pub telemetry_scroll: usize,
    /// Whether the `⌘F` terminal search bar is open.
    pub search_open: bool,
    /// Current query in the terminal search bar.
    pub search_query: String,
    /// Current search match indicator `(current_1based, total)`.
    pub search_match: (usize, usize),
    /// Terminal font size (`9.0..=28.0`, default `13.0`).
    pub font_size: f32,
    /// App-level (Global) feature flags (`On` / `Off`, out-of-the-box defaults).
    pub features: GlobalFeatureFlags,
    /// Tabs opened from now on get no Rusterm skills and no startup text.
    pub plain_terminal: bool,
}

/// The size of the window until the host says another.
const WINDOW: (f32, f32) = (1000., 640.);

impl Default for Rusterm {
    /// Sample data, for [`app`]. [`live_app`] does not use it.
    fn default() -> Self {
        let mut rusterm = Self::new(sample::workspaces());
        rusterm.telemetry = Some(sample::telemetry());
        rusterm.sys_metrics = Some(sample::sys_metrics());
        rusterm
    }
}

impl Rusterm {
    pub fn new(workspaces: Vec<Workspace>) -> Self {
        Self {
            hive: None,
            hive_link: None,
            panel: Default::default(),
            profiles: vec![ProfileState {
                workspaces,
                ..Default::default()
            }],
            profile_index: 0,
            form: None,
            quick_tab_picker: None,

            close_confirm: None,
            app_settings_open: false,
            judge_settings: false,
            judge_gateway: false,
            rush_version: Default::default(),
            rush_query: 0,
            rush_results: None,
            pending_resume: Vec::new(),
            starts: Default::default(),
            awaited: Default::default(),
            msg_queue: Default::default(),
            expanded_queued_msgs: Default::default(),
            refusals: Default::default(),
            notices: Default::default(),
            two_tabs_hidden: Default::default(),
            typed: Default::default(),
            notice_tx: None,
            agy_taken: Default::default(),
            looks: Default::default(),
            signed_in: Default::default(),
            resume_tx: None,
            sign_in_tx: None,
            sign_in_asked: Default::default(),
            tab_settings_open: false,
            name_edit: None,
            tab_settings_for: None,
            presses: Default::default(),
            quit_dialog: None,
            update_build: None,
            update_needs_stop: false,
            restart_ask: None,
            asks: Default::default(),
            restart_error: None,
            arrived: None,
            holders_gone: None,
            quit_confirmed: false,
            reopening: Vec::new(),
            daemon_connected: false,
            daemon_pid: None,
            window: WINDOW,
            moves: 0,
            strip_fade: (false, false),
            ask_layout: inspector::AskLayoutMetrics::default(),
            strip_ctl: StripController::default(),
            tab_list: false,
            tab_menu: None,
            workspace_menu: None,
            workspace_sort_menu: false,
            activity_clock: 0,
            picker: None,
            telemetry: None,
            wanted: Default::default(),
            sys_metrics: None,
            history_minutes: 30,
            history: serde_json::Value::Null,
            telemetry_open: false,
            inspector_open: false,
            inspector_overlay_open: false,
            plain_terminal: false,
            inspector_sections: Default::default(),
            inspector_section_drag: None,
            section_drag_session: std::cell::RefCell::default(),
            messages_panel: Default::default(),
            inspector_pin_overrides: Default::default(),
            changes: Default::default(),
            context: Default::default(),
            shell_panel: Default::default(),
            pull_line: None,
            clock: Rc::new(Instant::now),
            filter_focused: Cell::new(false),
            telemetry_scroll: 0,
            search_open: false,
            search_query: String::new(),
            search_match: (0, 0),
            font_size: FONT_SIZE_DEFAULT,
            features: GlobalFeatureFlags::default(),
        }
    }

    /// Whether the window has room for the Inspector beside the terminal.
    fn inspector_fits(&self) -> bool {
        inspector::fits(self.window.0, self.font_size)
    }

    /// Whether the Inspector is currently shown as a temporary narrow overlay.
    fn inspector_overlay(&self) -> bool {
        !self.inspector_fits() && self.inspector_overlay_open
    }

    fn inspector_shown(&self) -> bool {
        if self.inspector_fits() {
            self.inspector_open
        } else {
            self.inspector_overlay_open
        }
    }

    fn inspected(&self) -> Option<&Session> {
        self.inspector_shown()
            .then(|| self.current().and_then(Workspace::current))
            .flatten()
    }

    /// The folder of the changes line, only while the line can be seen.
    fn counted_folder(&self) -> Option<PathBuf> {
        let session = self.inspected()?;
        let shown = self.section_open(session, process_page::InspectorSection::Overview);
        session.path.clone().filter(|_| shown)
    }

    /// When the elapsed time that the window shows changes next.
    fn next_tick(&self) -> Option<Instant> {
        let session = self.inspected()?;
        let now = (self.clock)();
        let status_tick = if session.exit.is_none() && session.status == Status::Idle {
            None
        } else {
            session
                .status_since
                .map(|since| inspector::next_change(since, now))
        };
        let queue_tick = self
            .section_open(session, process_page::InspectorSection::Messages)
            .then(|| self.earliest_messages_tick(session, msg_queue_view::wall_now_ms(), now))
            .flatten();
        match (status_tick, queue_tick) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether a dialog or a menu is open.
    fn has_modal_open(&self) -> bool {
        self.has_dialog_open()
            || self.panel.page == profile_view::Page::Menu
            || self.tab_list
            || self.tab_menu.is_some()
            || self.workspace_menu.is_some()
            || self.workspace_sort_menu
    }

    /// Whether something is in the place of the terminal of the shown tab, or
    /// over it. A login is a terminal of its own.
    fn terminal_is_covered(&self) -> bool {
        self.arrived.is_some()
            || self.panel.login.is_none() && (self.telemetry_open || self.has_modal_open())
    }

    /// Whether a dialog is open that a key must not leave behind. A menu is
    /// not one: it closes when something else is shown.
    fn has_dialog_open(&self) -> bool {
        !matches!(
            self.panel.page,
            profile_view::Page::Closed | profile_view::Page::Menu
        ) || self.panel.login.is_some()
            || self.hive.is_some()
            || self.form.is_some()
            || self.quick_tab_picker.is_some()
            || self.close_confirm.is_some()
            || self.app_settings_open
            || self.tab_settings_open
            || self.name_edit_in(false).is_some()
            || self.quit_dialog.is_some()
            || self.restart_ask.is_some()
            || self.picker.is_some()
            || self.arrived.is_some()
    }

    fn next_activity_seq(&mut self) -> u64 {
        self.activity_clock = self.activity_clock.saturating_add(1);
        self.activity_clock
    }

    /// Number of pinned workspaces at the front of `workspaces`.
    pub fn pinned_workspace_count(&self) -> usize {
        self.workspaces.iter().take_while(|w| w.pinned).count()
    }

    /// Ensures all pinned workspaces precede unpinned workspaces while preserving
    /// relative order within each zone and keeping `selected` on the same workspace.
    pub fn normalize_pinned_workspaces(&mut self) {
        if self.workspaces.is_empty() {
            self.selected = 0;
            return;
        }
        let selected = self.selected.min(self.workspaces.len() - 1);
        let pinned_total = self.workspaces.iter().filter(|w| w.pinned).count();
        let mut pinned = Vec::with_capacity(pinned_total);
        let mut unpinned = Vec::with_capacity(self.workspaces.len() - pinned_total);
        let mut next_selected = 0;
        for (i, workspace) in self.workspaces.drain(..).enumerate() {
            if workspace.pinned {
                if i == selected {
                    next_selected = pinned.len();
                }
                pinned.push(workspace);
            } else {
                if i == selected {
                    next_selected = pinned_total + unpinned.len();
                }
                unpinned.push(workspace);
            }
        }
        pinned.extend(unpinned);
        self.workspaces = pinned;
        self.selected = next_selected;
    }

    /// Pins or unpins the workspace at `index`, moving it across the partition
    /// boundary while keeping `self.selected` tracking the same workspace.
    /// Returns the workspace's new index, or `None` if `index` is out of range.
    pub fn set_workspace_pinned(&mut self, index: usize, pinned: bool) -> Option<usize> {
        if index >= self.workspaces.len() {
            return None;
        }
        if self.workspaces[index].pinned == pinned {
            return Some(index);
        }
        let pinned_count = self.pinned_workspace_count();
        let target = if pinned {
            pinned_count
        } else {
            pinned_count.saturating_sub(1)
        };
        let mut workspace = self.workspaces.remove(index);
        workspace.pinned = pinned;
        let target = target.min(self.workspaces.len());
        self.workspaces.insert(target, workspace);
        if self.selected == index {
            self.selected = target;
        } else if index < target && self.selected > index && self.selected <= target {
            self.selected -= 1;
        } else if target < index && self.selected >= target && self.selected < index {
            self.selected += 1;
        }
        if !pinned && self.workspace_sort != SortOrder::Manual {
            self.apply_workspace_sort_tracking(Some(target))
        } else {
            Some(target)
        }
    }

    /// Toggles the pinned state of the workspace at `index`.
    pub fn toggle_workspace_pinned(&mut self, index: usize) -> Option<usize> {
        let pinned = !self.workspaces.get(index)?.pinned;
        self.set_workspace_pinned(index, pinned)
    }

    /// Sets the sidebar workspace sort order and immediately sorts the unpinned zone.
    pub fn set_workspace_sort(&mut self, order: SortOrder) {
        self.workspace_sort = order;
        self.apply_workspace_sort();
    }

    /// Stably sorts the unpinned workspace partition (`pinned_workspace_count..`)
    /// according to `self.workspace_sort`, preserving pinned workspace manual
    /// order and tracking `self.selected` by identity so the shown workspace
    /// never jumps.
    pub fn apply_workspace_sort(&mut self) {
        self.apply_workspace_sort_tracking(None);
    }

    fn apply_workspace_sort_tracking(&mut self, tracked: Option<usize>) -> Option<usize> {
        if self.workspace_sort == SortOrder::Manual {
            return tracked;
        }
        let pinned = self.pinned_workspace_count();
        let unpinned_len = self.workspaces.len().saturating_sub(pinned);
        if unpinned_len <= 1 {
            return tracked;
        }
        let mut order: Vec<usize> = (pinned..self.workspaces.len()).collect();
        order.sort_by(|&a, &b| {
            compare_workspaces(
                &self.workspaces[a],
                &self.workspaces[b],
                self.workspace_sort,
            )
        });
        if order
            .iter()
            .enumerate()
            .all(|(offset, &idx)| idx == pinned + offset)
        {
            return tracked;
        }
        let mut tail: Vec<Option<Workspace>> = self.workspaces.drain(pinned..).map(Some).collect();
        let mut next_selected = self.selected;
        let mut next_tracked = tracked;
        for (offset, old_idx) in order.into_iter().enumerate() {
            let new_idx = pinned + offset;
            if self.selected == old_idx {
                next_selected = new_idx;
            }
            if tracked == Some(old_idx) {
                next_tracked = Some(new_idx);
            }
            let workspace = tail[old_idx - pinned]
                .take()
                .expect("unique unpinned workspace index");
            self.workspaces.push(workspace);
        }
        self.selected = next_selected;
        next_tracked
    }

    /// Sets the tab sort order for the workspace at `workspace_index` and
    /// immediately sorts its unpinned tab zone.
    pub fn set_tab_sort(&mut self, workspace_index: usize, order: SortOrder) -> bool {
        let Some(ws) = self.workspaces.get_mut(workspace_index) else {
            return false;
        };
        ws.tab_sort = order;
        ws.apply_tab_sort();
        true
    }

    /// Moves a tab in `workspace_index` by `delta` within its pin zone.
    pub fn move_session(&mut self, workspace_index: usize, tab_index: usize, delta: isize) -> bool {
        self.workspaces
            .get_mut(workspace_index)
            .is_some_and(|ws| ws.move_session(tab_index, delta))
    }

    pub fn current(&self) -> Option<&Workspace> {
        self.workspaces.get(self.selected)
    }

    pub fn current_mut(&mut self) -> Option<&mut Workspace> {
        let index = self.selected;
        self.workspaces.get_mut(index)
    }

    /// Where new tabs of the current workspace start.
    fn folder(&self) -> Option<PathBuf> {
        self.current()?.folder.clone()
    }

    /// The same for the workspace with the session `id`.
    fn folder_of(&self, id: SessionId) -> Option<PathBuf> {
        let has = |w: &&Workspace| w.sessions.iter().any(|s| s.live == Some(id));
        self.workspaces.iter().find(has)?.folder.clone()
    }

    /// Name of the workspace containing the live session `id`.
    fn workspace_name_of(&self, id: SessionId) -> Option<String> {
        let has = |w: &&Workspace| w.sessions.iter().any(|s| s.live == Some(id));
        self.workspaces.iter().find(has).map(|w| w.name.clone())
    }

    /// The folder of the tab with the session `id`.
    fn path_of(&self, id: SessionId) -> Option<PathBuf> {
        let mut all = self.workspaces.iter().flat_map(|w| &w.sessions);
        all.find(|s| s.live == Some(id))?.path.clone()
    }

    /// Adds a workspace at the end and selects it.
    fn add_workspace(&mut self, mut workspace: Workspace) {
        let seq = self.next_activity_seq();
        workspace.last_active_seq = seq;
        for session in &mut workspace.sessions {
            if session.last_active_seq == 0 {
                session.last_active_seq = seq;
            }
        }
        self.workspaces.push(workspace);
        self.selected = self.workspaces.len() - 1;
        self.apply_workspace_sort();
    }

    /// Sessions with this status, in all workspaces.
    pub fn count(&self, status: Status) -> usize {
        self.workspaces.iter().map(|w| w.count(status)).sum()
    }

    /// Indexes of the workspaces the sidebar shows, in order.
    pub fn visible(&self) -> Vec<usize> {
        let needle = self.filter.trim().to_lowercase();
        self.workspaces
            .iter()
            .enumerate()
            .filter(|(_, w)| needle.is_empty() || w.name.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect()
    }

    /// Selects a workspace. An index out of range does nothing.
    pub fn select_workspace(&mut self, index: usize) {
        if index < self.workspaces.len() {
            let seq = self.next_activity_seq();
            self.workspaces[index].last_active_seq = seq;
            self.selected = index;
            self.apply_workspace_sort();
        }
    }

    /// Selects a tab of the current workspace. An index out of range does
    /// nothing.
    pub fn select_session(&mut self, index: usize) {
        if self
            .workspaces
            .get(self.selected)
            .is_some_and(|w| index < w.sessions.len())
        {
            let seq = self.next_activity_seq();
            let ws_idx = self.selected;
            let workspace = &mut self.workspaces[ws_idx];
            workspace.selected = index;
            workspace.sessions[index].last_active_seq = seq;
            workspace.last_active_seq = seq;
            workspace.apply_tab_sort();
            self.apply_workspace_sort();
        }
    }

    /// Adds a tab to the current workspace and selects it.
    pub fn open_session(&mut self, mut session: Session) {
        if self.selected < self.workspaces.len() {
            let seq = self.next_activity_seq();
            session.last_active_seq = seq;
            let ws_idx = self.selected;
            let workspace = &mut self.workspaces[ws_idx];
            workspace.last_active_seq = seq;
            workspace.sessions.push(session);
            workspace.selected = workspace.sessions.len() - 1;
            workspace.apply_tab_sort();
            self.apply_workspace_sort();
        }
    }

    /// Removes a tab of the current workspace. Pinned tabs cannot be closed
    /// directly and return `None`. The selected tab stays selected; when it is
    /// the removed one, the tab that takes its place is.
    pub fn close_session(&mut self, index: usize) -> Option<Session> {
        let workspace = self.current_mut()?;
        if index >= workspace.sessions.len() || workspace.sessions[index].pinned {
            return None;
        }
        let session = workspace.sessions.remove(index);
        if index < workspace.selected {
            workspace.selected -= 1;
        }
        workspace.selected = workspace
            .selected
            .min(workspace.sessions.len().saturating_sub(1));
        Some(session)
    }

    /// Resolves the effective Auto-Ask value and source for `(ws_idx, tab_idx)`
    /// across Global (`bool`) → Profile → Workspace (`FeatureFlag`) → Tab (`FeatureFlag`).
    pub fn resolve_auto_nudge(&self, ws_idx: usize, tab_idx: usize) -> (bool, AutoNudgeSource) {
        self.effective(self.features.auto_nudge, ws_idx, Some(tab_idx))
    }

    /// Collects `(global_default, vec![(session_id, effective_enabled)])` for
    /// syncing to `rustermd`.
    fn auto_nudge_sync_payload(&self) -> (bool, Vec<(SessionId, bool)>) {
        let mut sessions = Vec::new();
        for profile in &self.profiles {
            for (wi, ws) in profile.workspaces.iter().enumerate() {
                for (ti, tab) in ws.sessions.iter().enumerate() {
                    if let Some(id) = tab.live.filter(|_| tab.tty_parent.is_none()) {
                        sessions.push((
                            id,
                            profile.effective(self.features.auto_nudge, wi, Some(ti)).0,
                        ));
                    }
                }
            }
            // Closed, but its shell still runs. Nobody would see the text.
            let closed = profile.closed_tabs.iter();
            sessions.extend(closed.filter_map(|tab| Some((tab.session.live?, false))));
        }
        (self.features.auto_nudge, sessions)
    }

    /// Pushes a closed tab onto the LIFO reopen stack (capped at
    /// [`MAX_CLOSED_TABS`]). Returns the evicted oldest entry's live
    /// `SessionId`, if any, so the caller can hard-close its parked PTY.
    fn push_closed_tab(&mut self, mut entry: ClosedTab) -> Option<SessionId> {
        // Its question goes with it, and it comes back without one.
        entry.session.asking = false;
        entry.session.forwarded_waiting = false;
        let evicted = if self.closed_tabs.len() >= MAX_CLOSED_TABS {
            self.closed_tabs.remove(0).session.live
        } else {
            None
        };
        self.closed_tabs.push(entry);
        evicted
    }

    /// Pins or unpins a tab in the workspace at `workspace_index`.
    pub fn set_session_pinned(
        &mut self,
        workspace_index: usize,
        tab_index: usize,
        pinned: bool,
    ) -> Option<usize> {
        self.workspaces
            .get_mut(workspace_index)?
            .set_pinned(tab_index, pinned)
    }

    /// Toggles the pinned state of `tab_index` in the current workspace.
    pub fn toggle_session_pinned(&mut self, tab_index: usize) -> Option<usize> {
        let workspace = self.current_mut()?;
        let pinned = !workspace.sessions.get(tab_index)?.pinned;
        workspace.set_pinned(tab_index, pinned)
    }

    /// Renames the workspace at `index`. Trims whitespace and falls back to
    /// [`discover::default_name`] when empty.
    pub fn rename_workspace(&mut self, index: usize, name: &str) {
        let Some(workspace) = self.workspaces.get_mut(index) else {
            return;
        };
        let trimmed = name.trim();
        let next = if trimmed.is_empty() {
            discover::default_name(workspace.folder.as_deref())
        } else {
            trimmed.replace(char::is_control, "?")
        };
        workspace.name = next;
        self.apply_workspace_sort();
    }

    /// Updates the workspace at `index` with a new `folder` and/or `name`
    /// without disturbing existing sessions. When `name` is `Some("")` (or
    /// whitespace), derives the name from the (possibly updated) folder.
    pub fn update_workspace(
        &mut self,
        index: usize,
        folder: Option<PathBuf>,
        name: Option<&str>,
    ) -> bool {
        self.update_workspace_tracking(index, folder, name)
            .is_some()
    }

    fn update_workspace_tracking(
        &mut self,
        index: usize,
        folder: Option<PathBuf>,
        name: Option<&str>,
    ) -> Option<usize> {
        let workspace = self.workspaces.get_mut(index)?;
        if let Some(path) = folder {
            workspace.folder = Some(path);
        }
        if let Some(raw_name) = name {
            let trimmed = raw_name.trim();
            let next = if trimmed.is_empty() {
                discover::default_name(workspace.folder.as_deref())
            } else {
                trimmed.replace(char::is_control, "?")
            };
            workspace.name = next;
        }
        self.apply_workspace_sort_tracking(Some(index))
    }

    /// Whether the workspace at `index` can move by `delta` while staying
    /// strictly inside its own partition (pinned `0..pinned_workspace_count`
    /// or unpinned `pinned_workspace_count..len`).
    pub fn can_move_workspace(&self, index: usize, delta: isize) -> bool {
        if index >= self.workspaces.len() || delta == 0 {
            return false;
        }
        let pinned_count = self.pinned_workspace_count();
        let (zone_start, zone_end) = if index < pinned_count {
            (0, pinned_count)
        } else {
            (pinned_count, self.workspaces.len())
        };
        index
            .checked_add_signed(delta)
            .is_some_and(|target| target >= zone_start && target < zone_end)
    }

    /// Moves the workspace at `index` by `delta` slots strictly within its own
    /// partition (pinned or unpinned) while keeping `self.selected` tracking
    /// the currently selected workspace. Moving an unpinned workspace while
    /// `workspace_sort != Manual` switches `workspace_sort` back to `Manual`.
    pub fn move_workspace(&mut self, index: usize, delta: isize) -> bool {
        if !self.can_move_workspace(index, delta) {
            return false;
        }
        let pinned_count = self.pinned_workspace_count();
        let target = index
            .checked_add_signed(delta)
            .expect("bounds verified by can_move_workspace");
        let workspace = self.workspaces.remove(index);
        self.workspaces.insert(target, workspace);
        if self.selected == index {
            self.selected = target;
        } else if index < target && self.selected > index && self.selected <= target {
            self.selected -= 1;
        } else if target < index && self.selected >= target && self.selected < index {
            self.selected += 1;
        }
        if index >= pinned_count && self.workspace_sort != SortOrder::Manual {
            self.workspace_sort = SortOrder::Manual;
        }
        true
    }

    /// Closes the workspace at `index` and returns its live session IDs for
    /// termination. Pinned workspaces cannot be closed directly until unpinned.
    /// When the last workspace is closed, creates a fresh default `~` workspace
    /// with one shell session so Rusterm is never empty.
    pub fn close_workspace(&mut self, index: usize) -> Vec<SessionId> {
        if index >= self.workspaces.len() || self.workspaces[index].pinned {
            return Vec::new();
        }
        let workspace = self.workspaces.remove(index);
        let live_ids: Vec<SessionId> = workspace
            .sessions
            .into_iter()
            .filter_map(|session| session.live)
            .collect();
        if self
            .form
            .as_ref()
            .is_some_and(|form| form.editing == Some(workspace.key.number()))
        {
            self.form = None;
        }
        self.close_confirm = None;
        if self.workspaces.is_empty() && self.profile.native() {
            let taken = unique_names::taken_workspaces(self, self.profile_index, None);
            let name = unique_names::decide_workspace_auto(&taken, "~");
            let home = Session::new("~", None, Program::Shell, Status::Idle);
            self.workspaces.push(Workspace::new(&name, vec![home]));
            self.selected = 0;
            self.filter.clear();
        } else {
            if index < self.selected {
                self.selected -= 1;
            }
            self.selected = self.selected.min(self.workspaces.len().saturating_sub(1));
        }
        live_ids
    }

    /// Sets the terminal font size, clamped to `9.0..=28.0`.
    pub fn set_font_size(&mut self, size: f32) -> f32 {
        self.font_size = clamp_font_size(size);
        self.font_size
    }

    /// Increases terminal font size by `1.0` logical pixel (up to `28.0`).
    pub fn zoom_in(&mut self) -> f32 {
        self.set_font_size(self.font_size + FONT_SIZE_STEP)
    }

    /// Decreases terminal font size by `1.0` logical pixel (down to `9.0`).
    pub fn zoom_out(&mut self) -> f32 {
        self.set_font_size(self.font_size - FONT_SIZE_STEP)
    }

    /// Resets terminal font size to the default (`13.0`).
    pub fn zoom_reset(&mut self) -> f32 {
        self.set_font_size(FONT_SIZE_DEFAULT)
    }

    /// Workspace & tab layout synced to `rustermd` so a future GUI re-attach
    /// restores exact workspace ordering, selection, and live session IDs.
    fn daemon_layout(&self) -> DaemonLayout {
        DaemonLayout {
            snapshot: self.snapshot(),
            selected: self.selected,
            workspaces: self
                .profiles
                .iter()
                .flat_map(|p| &p.workspaces)
                .map(|w| DaemonWorkspaceLayout {
                    name: w.name.clone(),
                    folder: w.folder.clone(),
                    selected: w.persistent_selection(),
                    tabs: w
                        .persistent_tabs()
                        .map(|s| DaemonTabLayout {
                            tab_id: Some(s.tab_id.clone()),
                            folder: s.path.clone(),
                            live: s.live,
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    /// Reconstructs workspaces and seamlessly re-attaches all live sessions
    /// currently owned by `rustermd`. The settings of the file are applied
    /// before the window exists, so nothing is saved without them.
    fn reattach_from_daemon(
        status: &DaemonStatus,
        sessions: &Sessions,
        kept: Option<&Saved>,
    ) -> Self {
        let mut by_id: std::collections::BTreeMap<SessionId, &daemon::SessionInfo> =
            status.sessions.iter().map(|s| (s.id, s)).collect();
        let layout = status.layout.as_ref();
        let snapshot = layout
            .and_then(|l| l.snapshot.as_ref())
            .and_then(|v| serde_json::from_value::<Saved>(v.clone()).ok())
            .filter(Saved::valid);
        // The snapshot that came with the layout has the profiles and their
        // tabs. Without a layout the file has them. A layout without a snapshot
        // is of a window that had no profiles.
        let base = snapshot
            .as_ref()
            .or_else(|| layout.is_none().then_some(kept).flatten());
        let mut rusterm = match base {
            Some(saved) => {
                // A snapshot keeps the order that the window showed, also where
                // a sort by name or status would now give another one.
                let sort = snapshot.is_none();
                let mut rusterm =
                    Self::restore_profiles(saved, |path| sessions.shown_folder(path), sort);
                rusterm.attach_listed(sessions, layout, &mut by_id);
                rusterm.attach_unlisted(sessions, by_id, None, layout.is_none());
                rusterm
            }
            None => Self::from_layout(layout, sessions, kept, by_id),
        };
        for tab in rusterm.all_tabs_mut() {
            if let Some(id) = tab.live {
                sessions.name_terminal(id, &tab.tab_id);
                let agent = tab.other_agent.as_ref();
                let live = sessions.live(id).filter(|_| agent.is_some());
                if let Some((live, agent)) = live.zip(agent) {
                    let slot = live.agy_slot();
                    let mut seen = slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if agent.asked {
                        // Its `agy` may be on the way still.
                        seen.typed(std::time::Instant::now());
                    } else if !agent.waits {
                        seen.held = true;
                    }
                }
            }
        }
        rusterm.daemon_connected = true;
        rusterm.daemon_pid = Some(status.daemon_pid);
        rusterm
    }

    fn all_tabs_mut(&mut self) -> impl Iterator<Item = &mut Session> {
        let workspaces = self.profiles.iter_mut().flat_map(|p| &mut p.workspaces);
        workspaces.flat_map(|w| &mut w.sessions)
    }

    /// Attaches the live sessions of the listed tabs, by tab id, in the
    /// selected profile and in every other one. A session never goes to a tab of
    /// another profile or sign-in.
    fn attach_listed(
        &mut self,
        sessions: &Sessions,
        layout: Option<&DaemonLayout>,
        by_id: &mut std::collections::BTreeMap<SessionId, &daemon::SessionInfo>,
    ) {
        let listed = || {
            layout
                .iter()
                .flat_map(|l| &l.workspaces)
                .flat_map(|w| &w.tabs)
        };
        let named: std::collections::HashSet<SessionId> = listed().filter_map(|t| t.live).collect();
        // By tab id, and in their order when two tabs have the same one.
        let mut slots = std::collections::HashMap::<String, VecDeque<Option<SessionId>>>::new();
        for tab in listed() {
            if let Some(id) = tab.tab_id.as_deref().and_then(tab_id::normalized) {
                slots.entry(id).or_default().push_back(tab.live);
            }
        }
        for desk in &mut self.profiles {
            for tab in desk.workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
                let slot = slots.get_mut(&tab.tab_id).and_then(VecDeque::pop_front);
                if tab.live.is_some() {
                    continue;
                }
                let fits = |i: &&daemon::SessionInfo| {
                    i.binding.profile_id == desk.profile.id
                        && i.binding.auth_source == tab.auth_source
                };
                // The layout says which terminal the tab showed. The daemon's
                // record of a tab id is that of the start, and another tab can
                // have the terminal now.
                let info = slot
                    .flatten()
                    .and_then(|id| by_id.get(&id).copied().filter(fits))
                    .or_else(|| {
                        by_id
                            .values()
                            .copied()
                            .filter(|i| i.tab_id.as_deref() == Some(tab.tab_id.as_str()))
                            .filter(|i| !named.contains(&i.id))
                            .filter(fits)
                            .max_by_key(|i| (i.exit.is_none(), i.id))
                    });
                let Some(info) = info else {
                    continue;
                };
                by_id.remove(&info.id);
                let mut attached = sessions.attach_existing(info);
                attached.tab_id.clone_from(&tab.tab_id);
                attached.last_active_seq = tab.last_active_seq;
                attached.pinned = tab.pinned;
                attached.read_only = tab.read_only;
                attached.read_only_launch = tab.read_only_launch;
                attached.read_only_agent = tab.read_only_agent;
                attached.read_only_saw_agent = tab.read_only_saw_agent;
                attached.read_only_sessions = std::mem::take(&mut tab.read_only_sessions);
                attached.features = tab.features;
                attached.claude_session_id = tab.claude_session_id.take();
                attached.waiting_claude_session_id = tab.waiting_claude_session_id.take();
                attached.further_waiting_session_ids =
                    std::mem::take(&mut tab.further_waiting_session_ids);
                attached.other_agent = tab.other_agent.take();
                attached.resume_pending = tab.resume_pending;
                attached.own_waits = tab.own_waits;
                attached.efforts = std::mem::take(&mut tab.efforts);
                attached.session_name = tab.session_name.take();
                attached.former_name = tab.former_name.take();
                attached.named_here = tab.named_here;
                attached.claude_name = tab.claude_name.take();
                *tab = attached;
            }
        }
    }

    /// Attaches the live sessions that no list has (a tab opened by the CLI, or
    /// a profile whose entry was lost), each to the profile of its binding.
    fn attach_unlisted(
        &mut self,
        sessions: &Sessions,
        by_id: std::collections::BTreeMap<SessionId, &daemon::SessionInfo>,
        kept: Option<&SavedDesk>,
        by_folder: bool,
    ) {
        let mut names = TabNames::default();
        for tab in self.all_tabs_mut() {
            names.give(tab);
        }
        for info in by_id.into_values() {
            if !info.binding.valid() {
                continue;
            }
            let index = self
                .profiles
                .iter()
                .position(|p| p.profile.id == info.binding.profile_id)
                .unwrap_or_else(|| {
                    let mut p = ProfileState::default();
                    p.profile.id = info.binding.profile_id.clone();
                    p.profile.source = info.binding.auth_source;
                    p.profile.name = format!("Recovered {}", &info.binding.profile_id[..8]);
                    self.profiles.push(p);
                    self.profiles.len() - 1
                });
            let mut attached = sessions.attach_existing(info);
            names.give(&mut attached);
            let cleaned_ws = unique_names::clean_auto(&info.workspace);
            let matched = unique_names::match_unlisted_workspace(
                &self.profiles[index].workspaces,
                &info.workspace,
            );
            if let Some(ws_idx) = matched {
                let ws = &mut self.profiles[index].workspaces[ws_idx];
                // A daemon that keeps no tab ids: the file's tab in the same folder.
                if by_folder && info.tab_id.is_none() {
                    if let Some(tab) = ws.sessions.iter_mut().find(|t| {
                        t.live.is_none()
                            && t.path.as_ref() == Some(&info.folder)
                            && t.auth_source == info.binding.auth_source
                            && t.claude_session_id.is_none()
                            && t.waiting_claude_session_id.is_none()
                    }) {
                        let mut attached = attached;
                        attached.features = tab.features;
                        attached.pinned = tab.pinned;
                        attached.read_only = tab.read_only;
                        attached.read_only_launch = tab.read_only_launch;
                        attached.read_only_agent = tab.read_only_agent;
                        attached.read_only_saw_agent = tab.read_only_saw_agent;
                        attached.read_only_sessions = std::mem::take(&mut tab.read_only_sessions);
                        attached.other_agent = tab.other_agent.take();
                        *tab = attached;
                        continue;
                    }
                }
                ws.sessions.push(attached);
            } else {
                let taken = unique_names::taken_workspaces(self, index, None);
                let name = unique_names::decide_workspace_auto(&taken, &cleaned_ws);
                let mut ws = Workspace::new(&name, vec![attached]);
                ws.folder = Some(info.folder.clone());
                if let Some(saved) = kept.filter(|_| index == 0).and_then(|k| {
                    kept_workspace(Some(k), &name)
                        .or_else(|| kept_workspace(Some(k), &cleaned_ws))
                        .or_else(|| kept_workspace(Some(k), &info.workspace))
                }) {
                    apply_saved_workspace_settings(&mut ws, saved);
                }
                self.profiles[index].workspaces.push(ws);
            }
        }
        if self.profiles[0].workspaces.is_empty() {
            self.profiles[0].workspaces.push(Workspace::new(
                "home",
                vec![Session::new("~", None, Program::Shell, Status::Idle)],
            ));
        }
    }

    /// Sets recency and sort of every profile once its list is complete.
    fn order_profiles(&mut self) {
        let shown = self.profile_index;
        let mut clock = self.activity_clock;
        for index in 0..self.profiles.len() {
            self.profile_index = index;
            clock = clock.max(order_as_listed(&mut self.workspaces, true));
            let sort = self.workspace_sort;
            apply_desk_sort(self, sort);
        }
        self.profile_index = shown;
        self.activity_clock = clock;
    }

    /// A layout without a snapshot: the daemon's list of the Default profile's
    /// tabs, with the settings of the file.
    fn from_layout(
        layout: Option<&DaemonLayout>,
        sessions: &Sessions,
        kept: Option<&Saved>,
        mut by_id: std::collections::BTreeMap<SessionId, &daemon::SessionInfo>,
    ) -> Self {
        let desk = kept.map(Saved::default_desk);
        let mut workspaces: Vec<Workspace> = Vec::new();
        let mut selected = 0usize;
        for ws_layout in layout.iter().flat_map(|l| &l.workspaces) {
            let mut ws_sessions = Vec::new();
            for (tab_idx, tab) in ws_layout.tabs.iter().enumerate() {
                // A tab is matched by its id. A daemon that keeps no ids is
                // matched by the place of the tab and its folder.
                let layout_id = tab.tab_id.as_deref().and_then(tab_id::normalized);
                let saved_tab = desk.and_then(|kept| match &layout_id {
                    Some(id) => kept_tab_by_id(kept, id),
                    None => kept_tab_at(kept, &ws_layout.name, tab_idx, tab.folder.as_deref()),
                });
                let tab_id = layout_id.or_else(|| {
                    saved_tab.and_then(|saved| saved.tab_id.as_deref().and_then(tab_id::normalized))
                });
                if let Some(info) = tab
                    .live
                    .filter(|id| {
                        by_id
                            .get(id)
                            .is_some_and(|i| i.binding == Binding::default())
                    })
                    .and_then(|id| by_id.remove(&id))
                {
                    let mut session = sessions.attach_existing(info);
                    if let (None, Some(tab_id)) = (&info.tab_id, tab_id) {
                        session.tab_id = tab_id;
                    }
                    // The live session has the newer state; only the settings come from the file.
                    if let Some(saved) = saved_tab {
                        apply_saved_tab_settings(&mut session, saved);
                    }
                    ws_sessions.push(session);
                    continue;
                }
                let shown = tab
                    .folder
                    .as_deref()
                    .map_or_else(|| "~".to_owned(), |p| sessions.shown_folder(p));
                let mut placeholder = match saved_tab {
                    Some(saved) => saved_tab_session(saved, shown),
                    None => Session::new(&shown, None, Program::Shell, Status::Idle),
                };
                // The folder of the daemon's layout is the newer one.
                placeholder.path.clone_from(&tab.folder);
                if let Some(tab_id) = tab_id {
                    placeholder.tab_id = tab_id;
                }
                ws_sessions.push(placeholder);
            }
            if !ws_sessions.is_empty() {
                let mut ws = Workspace::new(&ws_layout.name, ws_sessions);
                if let Some(saved) = kept_workspace(desk, &ws_layout.name) {
                    apply_saved_workspace_settings(&mut ws, saved);
                }
                ws.folder.clone_from(&ws_layout.folder);
                ws.selected = ws_layout.selected.min(ws.sessions.len().saturating_sub(1));
                workspaces.push(ws);
            }
        }
        if let Some(layout) = layout {
            selected = layout.selected;
        }
        let mut rusterm = Self::new(workspaces);
        if let Some(kept) = desk {
            rusterm.profile = kept.profile.clone();
            rusterm.filter.clone_from(&kept.filter);
            rusterm.workspace_sort = kept.workspace_sort;
        }
        // The other profiles of the file, with their live sessions.
        if let Some(kept) = kept {
            let mut all = Self::restored(kept, |path| sessions.shown_folder(path));
            all.profiles.retain(|p| !p.profile.native());
            let shown = kept.profile_index;
            all.profiles.insert(0, rusterm.profiles.remove(0));
            rusterm.profiles = all.profiles;
            rusterm.profile_index = shown.min(rusterm.profiles.len() - 1);
            rusterm.attach_listed(sessions, None, &mut by_id);
        }
        // Sessions added after the layout are last in their workspace, so they
        // are also the least recent; the order is set once the list is complete.
        rusterm.attach_unlisted(sessions, by_id, desk, false);
        let shown = rusterm.profile_index;
        rusterm.profile_index = 0;
        rusterm.selected = selected.min(rusterm.workspaces.len().saturating_sub(1));
        rusterm.profile_index = shown;
        rusterm.order_profiles();
        if let Some(saved) = kept {
            apply_saved_app_settings(&mut rusterm, saved);
        }
        rusterm
    }

    /// What a window without a file shows: one workspace with one shell.
    pub(crate) fn first_start() -> Self {
        let home = Session::new("~", None, Program::Shell, Status::Idle);
        Self::new(vec![Workspace::new("home", vec![home])])
    }

    /// What of this is there again after a restart.
    pub(crate) fn saved(&self) -> Saved {
        let font_size =
            ((self.font_size - FONT_SIZE_DEFAULT).abs() > f32::EPSILON).then_some(self.font_size);
        Saved {
            active: self.save_desk(self),
            profile_index: self.profile_index,
            inactive: self
                .profiles
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != self.profile_index)
                .map(|(_, p)| self.save_desk(p))
                .collect(),
            features: self.features,
            font_size,
            inspector_open: self.inspector_open,
            inspector_sections: self.inspector_sections.to_saved(),
            plain_terminal: self.plain_terminal,
        }
    }
    fn save_desk(&self, desk: &ProfileState) -> SavedDesk {
        let saved_tab = |session: &Session| SavedTab {
            auth_source: session.auth_source,
            tab_id: Some(session.tab_id.clone()),
            folder: session.path.clone(),
            pinned: session.pinned,
            claude_session_id: session.claude_session_id.clone(),
            waiting_claude_session_id: session.waiting_claude_session_id.clone(),
            further_waiting_session_ids: session.further_waiting_session_ids.clone(),
            other_agent: session.other_agent.clone(),
            resume_pending: session.resume_pending,
            own_waits: session.own_waits,
            session_name: session.session_name.clone(),
            // Only when it says more than the name does.
            former_name: session
                .former_name
                .clone()
                .filter(|former| session.session_name.as_ref() != Some(former)),
            named_here: session.named_here,
            // Keeps the conversation and name source across restarts, including
            // for tabs not named in Rusterm and while an inner `claude` holds the id.
            claude_name: session.claude_name.clone(),
            last_status: session
                .parked_status
                .or(Some(session.status).filter(|status| *status != Status::Idle))
                .map(|status| status_str(status).to_owned()),
            task_summary: session.task_summary.clone(),
            claude_efforts: effort::listed(
                &session.efforts,
                Some(&session.conversations().collect::<Vec<_>>()),
            ),
            read_only: session.read_only,
            // Keep remembered read-only IDs even after a conversation ends so
            // resuming it later (including across restarts) stays read-only.
            read_only_sessions: session.read_only_sessions.clone(),
            features: session.features,
        };
        // The ids that wait for the disk are decided first, when they must be.
        let tab = |session: &Session| match self.to_save(session) {
            Some(decided) => saved_tab(&decided),
            None => saved_tab(session),
        };
        let workspace = |workspace: &Workspace| {
            let mut tabs: Vec<_> = workspace.persistent_tabs().map(tab).collect();
            let mut selected = workspace.persistent_selection();
            let back = self
                .reopening
                .iter()
                .filter(|back| back.workspace == workspace.key.number());
            for back in back {
                let at = back.at.min(tabs.len());
                // The tab that is shown stays the one that is.
                selected += usize::from(!tabs.is_empty() && at <= selected);
                tabs.insert(at, tab(&back.session));
            }
            SavedWorkspace {
                worktree_layout: workspace.worktree_layout,
                name: workspace.name.clone(),
                folder: workspace.folder.clone(),
                selected,
                pinned: workspace.pinned,
                tab_sort: workspace.tab_sort,
                features: workspace.features,
                console_tab_id: workspace.console_tab_id.clone(),
                tabs,
            }
        };
        SavedDesk {
            profile: desk.profile.clone(),
            filter: desk.filter.clone(),
            selected: desk.selected,
            workspaces: desk.workspaces.iter().map(workspace).collect(),
            workspace_sort: desk.workspace_sort,
        }
    }

    /// The window as `saved` has it, with no shell yet. A place beyond the
    /// end is the last one, and every workspace has a tab.
    fn restored(saved: &Saved, shown: impl Fn(&Path) -> String) -> Self {
        Self::restore_profiles(saved, shown, true)
    }

    fn restore_profiles(saved: &Saved, shown: impl Fn(&Path) -> String, sort: bool) -> Self {
        let mut rusterm = Self::restore_desk(&saved.active, &shown, sort);
        for (index, next) in saved.inactive.iter().enumerate() {
            let mut other = Self::restore_desk(next, &shown, sort);
            rusterm.activity_clock = rusterm.activity_clock.max(other.activity_clock);
            let dest = if index < saved.profile_index {
                index
            } else {
                index + 1
            };
            rusterm.profiles.insert(dest, other.profiles.remove(0));
        }
        rusterm.profile_index = saved.profile_index.min(rusterm.profiles.len() - 1);
        apply_saved_app_settings(&mut rusterm, saved);
        rusterm
    }
    fn restore_desk(saved: &SavedDesk, shown: &impl Fn(&Path) -> String, sort: bool) -> Self {
        let tab = |saved: &SavedTab| {
            let folder = saved
                .folder
                .as_deref()
                .map_or_else(|| "~".to_owned(), shown);
            saved_tab_session(saved, folder)
        };
        let workspace = |saved: &SavedWorkspace| {
            let mut sessions: Vec<Session> = saved.tabs.iter().map(tab).collect();
            if sessions.is_empty() {
                let default_tab = SavedTab {
                    auth_source: Default::default(),
                    tab_id: None,
                    folder: saved.folder.clone(),
                    pinned: false,
                    claude_session_id: None,
                    waiting_claude_session_id: None,
                    further_waiting_session_ids: Vec::new(),
                    other_agent: None,
                    resume_pending: false,
                    own_waits: false,
                    session_name: None,
                    former_name: None,
                    named_here: false,
                    claude_name: None,
                    last_status: None,
                    task_summary: None,
                    claude_efforts: Default::default(),
                    read_only: false,
                    read_only_sessions: Default::default(),
                    features: FeatureOverrides::default(),
                };
                sessions.push(tab(&default_tab));
            }
            let mut workspace = Workspace::new(&saved.name, sessions);
            workspace.selected = saved.selected.min(workspace.sessions.len() - 1);
            apply_saved_workspace_settings(&mut workspace, saved);
            workspace
        };
        let mut workspaces: Vec<Workspace> = saved.workspaces.iter().map(workspace).collect();
        let clock = order_as_listed(&mut workspaces, sort);
        let mut rusterm = Self::new(workspaces);
        rusterm.profile = saved.profile.clone();
        rusterm.filter.clone_from(&saved.filter);
        let source = rusterm.profile.source;
        if !rusterm.profile.native() {
            for t in rusterm.workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
                if t.auth_source == AuthSource::Native {
                    t.auth_source = source
                }
            }
        }
        rusterm.activity_clock = clock;
        rusterm.selected = saved
            .selected
            .min(rusterm.workspaces.len().saturating_sub(1));
        rusterm.workspace_sort = saved.workspace_sort;
        if sort {
            apply_desk_sort(&mut rusterm, saved.workspace_sort);
        }
        rusterm
    }

    /// Single window-wide check: whether Claude conversation `id` is read-only
    /// on `tab` or remembered on any tab across workspaces/profiles (#515, Rule 7).
    pub(crate) fn is_claude_conversation_read_only(&self, tab: &Session, id: &str) -> bool {
        tab.is_claude_read_only(id)
            || self
                .profiles
                .iter()
                .flat_map(|p| &p.workspaces)
                .flat_map(|w| &w.sessions)
                .any(|s| s.read_only_sessions.contains(id))
    }

    fn resume_command(
        binding: &Binding,
        id: &str,
        effort: Option<&str>,
        read_only_settings: Option<&Path>,
    ) -> String {
        let mut line = format!("{} --resume {id}", binding.auth_source.claude_command());
        if let Some(settings_file) = read_only_settings {
            line.push(' ');
            line.push_str(&roles::claude_read_only_resume_args(settings_file));
        }
        format!("{}\r", effort::with(line, effort))
    }

    fn shown_live(&self) -> Option<SessionId> {
        if self.panel.login.is_some() {
            return self.panel.login;
        }
        self.current()
            .and_then(Workspace::current)
            .and_then(|session| session.live)
    }

    fn in_owner(&mut self, id: SessionId, apply: impl FnOnce(&mut Self)) {
        if let Some(owner) = self.owner(id) {
            let prev = std::mem::replace(&mut self.profile_index, owner);
            later::then_put_back(self, apply, |h| h.profile_index = prev);
        }
    }
    fn tab_id_of(&self, id: SessionId) -> Option<String> {
        let (ws_idx, tab_idx) = find_session_location(self, id)?;
        Some(self.workspaces[ws_idx].sessions[tab_idx].tab_id.clone())
    }

    fn live_session(&mut self, id: SessionId) -> Option<&mut Session> {
        self.workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.sessions)
            .find(|session| session.live == Some(id))
    }

    /// Whether the tab of the session `id` shows another folder or branch than this.
    fn is_elsewhere(&self, id: SessionId, path: &Path, branch: Option<&str>) -> bool {
        self.profiles
            .iter()
            .flat_map(|p| &p.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .any(|session| {
                session.live == Some(id)
                    && (session.path.as_deref() != Some(path)
                        || session.branch.as_deref() != branch)
            })
    }

    /// The shell of a session is in another folder or branch.
    fn session_moved(
        &mut self,
        id: SessionId,
        path: PathBuf,
        folder: String,
        branch: Option<String>,
    ) {
        if let Some((ws_idx, tab_idx)) = find_session_location(self, id) {
            let ws = &mut self.workspaces[ws_idx];
            let session = &mut ws.sessions[tab_idx];
            let name_changed = session.folder != folder;
            session.path = Some(path);
            session.folder = folder;
            session.branch = branch;
            if name_changed && ws.tab_sort == SortOrder::Name {
                ws.apply_tab_sort();
            }
        }
    }

    /// Whether the tab of the session `id` shows something else than this
    /// end of its shell, this report of its program, and this Claude session info.
    fn is_outdated(
        &self,
        id: SessionId,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        detected_claude: Option<&ClaudeSessionInfo>,
    ) -> bool {
        self.profiles
            .iter()
            .flat_map(|p| &p.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .any(|session| {
                if session.live != Some(id) {
                    return false;
                }
                if self.sees_something_new(session, exit, report, detected_claude) {
                    return true;
                }
                let next = self.shown_update(session, exit, report, detected_claude);
                (
                    session.exit,
                    (session.program, session.status, session.reported),
                    session.block_kind,
                    session.task_title.as_deref(),
                    session.task_message.as_deref(),
                    session.task_summary.as_deref(),
                    session.progress,
                    session.subtasks,
                    session.restored_status_pending,
                ) != (
                    next.exit,
                    (next.program, next.status, next.reported),
                    next.block_kind,
                    next.task_title.as_deref(),
                    next.task_message.as_deref(),
                    next.task_summary.as_deref(),
                    next.progress,
                    next.subtasks,
                    next.restored_status_pending,
                )
            })
    }

    /// What the tab shows after a look at it. What waits for the disk counts as
    /// far as it is known.
    fn shown_update(
        &self,
        tab: &Session,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        detected: Option<&ClaudeSessionInfo>,
    ) -> SessionUpdate {
        if tab.changes.is_empty() {
            return resolved_session_update(tab, exit, report, detected);
        }
        resolved_session_update(&self.without_the_disk(tab), exit, report, detected)
    }

    /// Whether the profile needs no sign-in, or was seen signed in.
    pub(crate) fn is_signed_in(&self, profile: &str) -> bool {
        profile == profiles::DEFAULT || self.signed_in.contains(profile)
    }

    /// Asks once whether the profile of a tab is signed in, when only that
    /// keeps its waiting id.
    pub(crate) fn ask_sign_in(&mut self, profile: usize, auth_source: AuthSource) {
        let id = self.profiles[profile].profile.id.clone();
        if self.signed_in.contains(&id) || !self.may_ask_sign_in(&id, Instant::now()) {
            return;
        }
        let binding = profiles::Binding {
            profile_id: id.clone(),
            auth_source,
        };
        let Some(tx) = self.sign_in_tx.clone() else {
            return;
        };
        self.sign_in_asked.insert(id, None);
        std::thread::spawn(move || {
            let ok = auth::Job::Check.execute(&binding).is_ok();
            tx.send((binding.profile_id, ok));
        });
    }

    fn may_ask_sign_in(&self, profile: &str, now: Instant) -> bool {
        match self.sign_in_asked.get(profile) {
            None => true,
            Some(refused) => refused.is_some_and(|at| {
                now.saturating_duration_since(at) >= std::time::Duration::from_secs(60)
            }),
        }
    }

    fn signed_in_answer(&mut self, profile: String, ok: bool) {
        if !ok {
            // Asked again when the conversation is seen a minute from now.
            self.sign_in_asked.insert(profile, Some(Instant::now()));
            return;
        }
        for desk in &mut self.profiles {
            if desk.profile.id != profile {
                continue;
            }
            for tab in desk.workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
                Self::is_signed_in_now(tab);
            }
        }
        self.signed_in.insert(profile);
    }

    /// The shell of a session ended, its program reported something, or its
    /// active Claude Code session ID / name changed.
    fn session_changed(
        &mut self,
        id: SessionId,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        detected_claude: Option<&ClaudeSessionInfo>,
        keep_claude: bool,
    ) {
        if let Some((ws_idx, tab_idx)) = find_session_location(self, id) {
            let prev_status = self.workspaces[ws_idx].sessions[tab_idx].status;
            let prev_name = self.workspaces[ws_idx].sessions[tab_idx]
                .session_name
                .clone();
            let mut tab = self.workspaces[ws_idx].sessions[tab_idx].clone();
            let next = self.shown_update(&tab, exit, report, detected_claude);
            // With `keep_claude` the shell ends with a stop or a lost daemon,
            // and that is not Claude ending: its ids and its name stay.
            self.see(&mut tab, exit, report, detected_claude, keep_claude);
            let status_changed = prev_status != next.status;
            let name_changed = prev_name != tab.session_name;
            let seq = status_changed.then(|| self.next_activity_seq());
            let now = (self.clock)();
            next.show_in(&mut tab, now);
            let ws = &mut self.workspaces[ws_idx];
            let session = &mut ws.sessions[tab_idx];
            *session = tab;
            if let Some(seq) = seq {
                self.moved_up(ws_idx, tab_idx, seq);
            } else if name_changed && ws.tab_sort != SortOrder::Manual {
                ws.apply_tab_sort();
            }
        }
    }

    /// The tab shows another status now: it counts as used, and a sort by
    /// status or by use places it anew.
    fn moved_up(&mut self, workspace: usize, tab: usize, seq: u64) {
        let ws = &mut self.workspaces[workspace];
        ws.sessions[tab].last_active_seq = seq;
        ws.last_active_seq = seq;
        ws.apply_tab_sort();
        self.apply_workspace_sort();
    }

    /// What the scan says of the `agy` of the tab `id`.
    fn agy_seen(
        &mut self,
        id: SessionId,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        look: &agy_scan::Look,
    ) {
        // A stop that was confirmed ends `agy`: that forgets nothing.
        if self.quit_confirmed {
            return;
        }
        let Some((workspace, tab)) = find_session_location(self, id) else {
            return;
        };
        let tab = &mut self.workspaces[workspace].sessions[tab];
        let asked = tab.asked_agy();
        tab.see_agent(exit, report, look);
        // The line was typed and no `agy` came: the tab says why it waits.
        if asked && !tab.asked_agy() && *look == agy_scan::Look::Gone {
            if let Some(waits) = tab.waiting_agy() {
                let (tab_id, waits) = (tab.tab_id.clone(), waits.to_owned());
                self.check_agy_first(&tab_id, &waits);
            }
        }
    }

    fn reveal_waiting_workspace(&mut self) {
        if !self.filter.is_empty() && !self.visible().contains(&self.selected) {
            self.filter.clear();
        }
    }

    /// Jumps to the next waiting session, in any workspace.
    pub fn select_next_waiting(&mut self) {
        if let Some((workspace, session)) = self.next_waiting() {
            let seq = self.next_activity_seq();
            self.selected = workspace;
            self.reveal_waiting_workspace();
            let ws = &mut self.workspaces[workspace];
            ws.selected = session;
            ws.last_active_seq = seq;
            ws.sessions[session].last_active_seq = seq;
            ws.apply_tab_sort();
            self.apply_workspace_sort();
        }
    }

    pub fn previous_tab(&mut self) {
        self.step_tab(false);
    }

    pub fn next_tab(&mut self) {
        self.step_tab(true);
    }

    pub fn previous_workspace(&mut self) {
        self.step_workspace(false);
    }

    pub fn next_workspace(&mut self) {
        self.step_workspace(true);
    }

    /// The next waiting session after the current tab. The search wraps
    /// around and ends on the current tab itself.
    fn next_waiting(&self) -> Option<(usize, usize)> {
        let all: Vec<(usize, usize)> = self
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(w, workspace)| (0..workspace.sessions.len()).map(move |s| (w, s)))
            .collect();
        let here = (self.selected, self.current().map_or(0, |w| w.selected));
        let start = all.iter().position(|&at| at == here).map_or(0, |i| i + 1);
        (0..all.len())
            .map(|step| all[(start + step) % all.len()])
            .find(|&(w, s)| {
                self.workspaces[w].sessions[s]
                    .shown_status()
                    .needs_attention()
            })
    }

    fn step_tab(&mut self, forward: bool) {
        let Some(ws) = self.workspaces.get(self.selected) else {
            return;
        };
        let next = step(ws.selected, ws.sessions.len(), forward);
        self.select_session(next);
    }

    fn step_workspace(&mut self, forward: bool) {
        let next = step(self.selected, self.workspaces.len(), forward);
        self.select_workspace(next);
    }
}

/// The index one before or after `index` of `count`, around the ends.
fn step(index: usize, count: usize, forward: bool) -> usize {
    if count == 0 {
        return index;
    }
    let by = if forward { 1 } else { count - 1 };
    (index + by) % count
}

/// The state of the window, as the actions read and change it.
type Shared = (ReadSignal<Rusterm>, WriteSignal<Rusterm>);

/// The running sessions. `None` when the window shows sample data.
type Ui = Option<Rc<Sessions>>;

/// Focus queue shared with shortcuts so nodes like `#terminal-search-input`
/// can be focused in both live and sample windows.
type FocusQueue = Rc<RefCell<Option<Queue<Action>>>>;

fn focus_node(focus: &FocusQueue, id: &str) {
    if let Some(queue) = &*focus.borrow() {
        queue.focus(id);
    }
}

/// The application with sample data: no tab runs a program. `wake` must ask
/// the event loop of the window host to call `Application::wake`.
/// Called by `main` before the window opens. A window that a restart started
/// waits here, before it reads any file, until the old one is gone.
pub fn prepare_restart(
    token: Option<&str>,
    home: Option<std::ffi::OsString>,
) -> Result<(), String> {
    restart_window::prepare(token, restart_window::channel_dir(home.as_deref()))
}

/// The window of a new Rusterm that could not finish a restart: it says why and
/// starts nothing.
pub fn restart_failed_app(wake: impl Fn() + Send + Sync + 'static, reason: String) -> WeaveApp {
    daemon_upgrade::unreachable(
        wake,
        daemon_upgrade::Unreachable::RestartFailed,
        reason,
        || {},
    )
}

pub fn app(wake: impl Fn() + Send + Sync + 'static, rusterm: Rusterm) -> WeaveApp {
    WeaveApp::new(wake, |cx| view_of(cx, signal(rusterm), None, None))
}

/// Lets the windows of this program read and keep the context usage of Claude
/// Code below `home` (`docs/context-usage.md`). Without it they do neither.
pub fn use_context_folders(home: &Path) {
    context_usage::set_folders(home);
}

/// The shell to start in a new tab.
pub struct Launch {
    pub options: SpawnOptions,
    /// rush was not found, and this is the user's `$SHELL`.
    pub fallback: bool,
}

/// Ensures non-fallback `rush` launches pass `-l` when no arguments are given,
/// so `Rusterm.app` launched from Finder/Dock/Spotlight runs `rush`'s developer
/// `PATH` bootstrap.
pub fn ensure_rush_login_arg(launch: &mut Launch) {
    if !launch.fallback
        && rush_bridge::is_rush_program(&launch.options.program)
        && launch.options.args.is_empty()
    {
        launch.options.args.push("-l".into());
    }
}

/// The shell of a new tab: see [`terminal::default_shell`], in the home
/// folder.
pub fn shell_launch() -> Result<Launch, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set, so there is no home folder")?;
    let shell = default_shell().map_err(|error| error.to_string())?;
    let mut launch = Launch {
        options: SpawnOptions::new(shell.program, home),
        fallback: shell.fallback,
    };
    ensure_rush_login_arg(&mut launch);
    Ok(launch)
}

/// What the "New workspace" dialog is about to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The folders that match what is typed.
    List,
    /// The folder that Create asks for.
    Create,
}

/// The application with one workspace and one shell tab. `launch` is asked
/// for each new tab; its error is shown in that tab.
pub fn live_app(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
) -> WeaveApp {
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        sessions::default_folder_picker(),
        None,
        None,
        Arc::new(notify::NoopNotifier),
        DEFAULT_UNDO_GRACE,
        None,
    )
}

/// [`live_app`] that keeps its workspaces and tabs in `file`. Like
/// [`live_app`], it serves no control socket, so an embedded or test window
/// never takes the installed Rusterm's address.
pub fn live_app_at(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: PathBuf,
) -> WeaveApp {
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        sessions::default_folder_picker(),
        Some(file),
        None,
        Arc::new(notify::NoopNotifier),
        DEFAULT_UNDO_GRACE,
        None,
    )
}

/// [`live_app`] bound to an explicit control socket path (and optional
/// persistence file), for integration tests and isolated instances.
pub fn live_app_with_control(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    socket: PathBuf,
) -> WeaveApp {
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        sessions::default_folder_picker(),
        file,
        Some(socket),
        Arc::new(notify::NoopNotifier),
        DEFAULT_UNDO_GRACE,
        None,
    )
}

/// [`live_app`] with explicit persistence file, optional control socket, and
/// configurable soft-close `undo_grace` (used by tests for deterministic Tier 1
/// live revival and Tier 2 cold-reopen verification).
pub fn live_app_with_undo_grace(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    control_socket: Option<PathBuf>,
    undo_grace: Duration,
) -> WeaveApp {
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        sessions::default_folder_picker(),
        file,
        control_socket,
        Arc::new(notify::NoopNotifier),
        undo_grace,
        None,
    )
}

/// [`live_app`] with an explicit background notification sink and optional
/// workspace persistence file.
pub fn live_app_with_notifier(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
) -> WeaveApp {
    let control_socket = file.as_ref().map(|_| control::default_socket_path());
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        sessions::default_folder_picker(),
        file,
        control_socket,
        notifier,
        DEFAULT_UNDO_GRACE,
        None,
    )
}

/// [`live_app`] connected to an existing `rustermd` daemon at `socket_path`
/// (re-attaching live sessions on startup and detaching cleanly on exit).
pub fn live_app_with_daemon(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    socket_path: PathBuf,
) -> WeaveApp {
    let control_socket = file.as_ref().map(|_| control::default_socket_path());
    live_app_with_daemon_and_control(
        wake,
        launch,
        clipboard,
        file,
        notifier,
        socket_path,
        control_socket,
    )
}

type WindowClock = Rc<dyn Fn() -> Instant>;

thread_local! {
    static NEXT_WINDOW_CLOCK: RefCell<Option<WindowClock>> = const { RefCell::new(None) };
}

/// Installs a clock for the next window created on this thread (for tests).
#[doc(hidden)]
pub fn clock_of_the_next_window(clock: impl Fn() -> Instant + 'static) {
    NEXT_WINDOW_CLOCK.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(clock));
    });
}

fn take_next_window_clock() -> Option<WindowClock> {
    NEXT_WINDOW_CLOCK.with(|slot| slot.borrow_mut().take())
}

thread_local! {
    static NEXT_WINDOW_SIGN_IN_ENV: RefCell<Option<agent_signin::SignInEnv>> = const { RefCell::new(None) };
}

/// Installs sign-in search folders and timeout for the next window created on
/// this thread (for tests, so real agent binaries are never started).
#[doc(hidden)]
pub fn sign_in_env_of_the_next_window(search_dirs: Vec<PathBuf>, timeout: std::time::Duration) {
    NEXT_WINDOW_SIGN_IN_ENV.with(|slot| {
        *slot.borrow_mut() = Some(agent_signin::SignInEnv {
            search_dirs,
            timeout,
        });
    });
}

#[allow(dead_code)]
fn take_next_window_sign_in_env() -> Option<agent_signin::SignInEnv> {
    NEXT_WINDOW_SIGN_IN_ENV.with(|slot| slot.borrow_mut().take())
}

/// Seeds sign-in outcomes, API key verification, and loaded catalogs on a
/// `Rusterm` state directly (for picture tests, so sample windows match design
/// states without starting external programs).
#[doc(hidden)]
pub fn seed_profile_roles_preview(
    rusterm: &mut Rusterm,
    claude: Option<agent_signin::CheckOutcome>,
    agy: Option<agent_signin::CheckOutcome>,
    codex: Option<agent_signin::CheckOutcome>,
    key_verified: Option<bool>,
    catalogs: Vec<agent_catalog::AgentCatalog>,
) {
    profile_view::seed_preview(rusterm, claude, agy, codex, key_verified, catalogs);
}

/// [`live_app_with_daemon`] with the control socket given by the caller, so
/// that a test can use its own socket and not the one of the user's Rusterm.
pub fn live_app_with_daemon_and_control(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    socket_path: PathBuf,
    control_socket: Option<PathBuf>,
) -> WeaveApp {
    let asked = DaemonClient::connect(&socket_path);
    let found = match asked.map(|client| with_status(client, file.as_deref())) {
        Ok(Ok(found)) => Some(found),
        Ok(Err(err)) if std::os::unix::net::UnixStream::connect(&socket_path).is_ok() => {
            return silent(wake, &err);
        }
        _ => None,
    };
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        sessions::default_folder_picker(),
        file,
        control_socket,
        notifier,
        DEFAULT_UNDO_GRACE,
        found,
    )
}

/// A `rustermd`, and what it said of its tabs.
type Found = (Arc<DaemonClient>, daemon::DaemonStatus);

/// Asks for the tabs before the window makes any. No answer does not mean that
/// there are none: the window would start them all beside those that run.
/// The closed tabs of the window before are ended first; `file` has its tabs.
fn with_status(client: DaemonClient, file: Option<&Path>) -> std::io::Result<Found> {
    let mut status = client.status_within(daemon_client::CLIENT_IO_TIMEOUT)?;
    let client = Arc::new(client);
    closed_tabs::end(&client, &mut status, file);
    Ok((client, status))
}

/// The window for a `rustermd` that listens and does not answer.
fn silent(wake: impl Fn() + Send + Sync + 'static, err: &std::io::Error) -> WeaveApp {
    eprintln!("{CLI}: {DAEMON} does not answer: {err}");
    daemon_upgrade::unreachable(
        wake,
        daemon_upgrade::Unreachable::Silent,
        daemon_upgrade::silence(err),
        || {
            daemon_upgrade::relaunch();
        },
    )
}

/// [`live_app`] that connects to or auto-spawns `rustermd` at `socket_path`,
/// falling back to in-process sessions if the daemon cannot be started.
pub fn live_app_auto_daemon(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    socket_path: PathBuf,
) -> WeaveApp {
    live_app_after_move(wake, launch, clipboard, file, notifier, socket_path, None)
}

/// [`live_app_auto_daemon`], for the first start after the move: with
/// `arrival` the window shows the report of the move first.
pub fn live_app_after_move(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    socket_path: PathBuf,
    arrival: Option<Box<move_view::Arrival>>,
) -> WeaveApp {
    let (file, control_socket) = kept_at(file);
    let asked = start_window::ask(&socket_path, file.as_deref());
    answered(
        wake,
        launch,
        clipboard,
        file,
        notifier,
        socket_path,
        arrival,
        control_socket,
        asked,
    )
}

/// The window of a start as `main` opens it: [`live_app_after_move`] with a
/// picture before `rustermd` has answered.
pub fn open_window(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    socket_path: PathBuf,
    arrival: Option<Box<move_view::Arrival>>,
) -> StartWindow {
    let (file, control_socket) = kept_at(file);
    open_window_with_control(
        wake,
        launch,
        clipboard,
        file,
        notifier,
        socket_path,
        arrival,
        control_socket,
    )
}

/// [`open_window`] with a control socket given by the caller, so that a test
/// does not take the one of the running app.
#[allow(clippy::too_many_arguments)]
pub fn open_window_with_control(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    socket_path: PathBuf,
    arrival: Option<Box<move_view::Arrival>>,
    control_socket: Option<PathBuf>,
) -> StartWindow {
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
    let told = Arc::clone(&wake);
    let (socket, kept) = (socket_path.clone(), file.clone());
    StartWindow::asking(
        wake,
        move || start_window::ask(&socket, kept.as_deref()),
        move |asked| {
            answered(
                move || told(),
                launch,
                clipboard,
                file,
                notifier,
                socket_path,
                arrival,
                control_socket,
                asked,
            )
        },
    )
}

/// Where the window keeps its workspaces, and its control socket.
fn kept_at(file: Option<PathBuf>) -> (Option<PathBuf>, Option<PathBuf>) {
    // The opt-in preview launcher runs alongside an installed Rusterm. Never
    // restore live sessions from its layout or claim its GUI control socket.
    let preview = std::env::var_os(crate::names::var!("HIVE_PREVIEW")).as_deref()
        == Some(std::ffi::OsStr::new("1"));
    let file = file.map(|path| {
        if preview {
            path.with_file_name("hive-preview-workspaces.json")
        } else {
            path
        }
    });
    let control_socket = file.as_ref().map(|_| {
        if preview {
            control::client_socket_path()
        } else {
            control::default_socket_path()
        }
    });
    (file, control_socket)
}

/// The title of the window of a channel, with its tabs and before them.
fn window_title(instance: &str) -> &'static str {
    if instance == names::CLI_PREVIEW {
        names::APP_PREVIEW
    } else {
        names::APP
    }
}

/// The window that the answers of `rustermd` lead to.
#[allow(clippy::too_many_arguments)]
fn answered(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    socket_path: PathBuf,
    arrival: Option<Box<move_view::Arrival>>,
    control_socket: Option<PathBuf>,
    asked: Asked,
) -> WeaveApp {
    let relaunch = || {
        daemon_upgrade::relaunch();
    };
    let found = match asked {
        Asked::Found(found) => Some(found),
        Asked::Alone => None,
        Asked::Stopping => {
            return daemon_upgrade::still_stopping(
                wake,
                socket_path,
                daemon_upgrade::relaunch,
                daemon_client::STOP_TIMEOUT,
            );
        }
        Asked::Old(counts) => {
            return daemon_upgrade::app(wake, socket_path, file, counts, relaunch);
        }
        Asked::Refused(error) => {
            let refused = daemon_upgrade::Unreachable::Refused;
            return daemon_upgrade::unreachable(wake, refused, error, relaunch);
        }
        Asked::Silent(err) => return silent(wake, &err),
    };
    // Only now: the windows above open the app again, and that start needs the
    // lock of the move.
    move_view::expect(arrival);
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        sessions::default_folder_picker(),
        file,
        control_socket,
        notifier,
        DEFAULT_UNDO_GRACE,
        found,
    )
}

/// The window that [`live_app_auto_daemon`] shows for a rustermd of another
/// protocol, with the step that reopens Rusterm given by the caller.
pub fn daemon_upgrade_app(
    wake: impl Fn() + Send + Sync + 'static,
    socket_path: PathBuf,
    file: Option<PathBuf>,
    relaunch: impl Fn() + 'static,
) -> WeaveApp {
    let counts = daemon_upgrade::Counts::look(&socket_path, file.as_deref());
    daemon_upgrade::app(wake, socket_path, file, counts, relaunch)
}

/// The window that [`live_app_auto_daemon`] shows while the previous rustermd is
/// still stopping, with the step that reopens Rusterm and the time limit given
/// by the caller.
pub fn still_stopping_app(
    wake: impl Fn() + Send + Sync + 'static,
    socket_path: PathBuf,
    relaunch: impl Fn() -> bool + 'static,
    limit: Duration,
) -> WeaveApp {
    daemon_upgrade::still_stopping(wake, socket_path, relaunch, limit)
}

/// [`live_app`] that calls `before_read` with the typed text, on the thread
/// that reads, before the dialog reads a folder. A test holds a read back
/// there, as a disk that does not answer would.
pub fn live_app_reading(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    before_read: impl Fn(Reading, &str) + Send + Sync + 'static,
) -> WeaveApp {
    window(
        wake,
        launch,
        clipboard,
        before_read,
        sessions::default_folder_picker(),
        None,
        None,
        Arc::new(notify::NoopNotifier),
        DEFAULT_UNDO_GRACE,
        None,
    )
}

/// [`live_app`] with a custom folder picker callback so tests can drive
/// `#browse-workspace-folder` without opening a native Finder dialog.
pub fn live_app_picking(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    pick_folder: impl Fn(Option<PathBuf>) -> Option<PathBuf> + Send + Sync + 'static,
) -> WeaveApp {
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        Arc::new(pick_folder),
        None,
        None,
        Arc::new(notify::NoopNotifier),
        DEFAULT_UNDO_GRACE,
        None,
    )
}

/// [`live_app_picking`] that also keeps its workspaces and tabs in `file`.
pub fn live_app_picking_at(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    file: PathBuf,
    pick_folder: impl Fn(Option<PathBuf>) -> Option<PathBuf> + Send + Sync + 'static,
) -> WeaveApp {
    window(
        wake,
        launch,
        clipboard,
        |_, _| {},
        Arc::new(pick_folder),
        Some(file),
        None,
        Arc::new(notify::NoopNotifier),
        DEFAULT_UNDO_GRACE,
        None,
    )
}

/// The window with running shells. It keeps its workspaces in `file`, if one
/// is given.
#[allow(clippy::too_many_arguments)]
fn window(
    wake: impl Fn() + Send + Sync + 'static,
    launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    clipboard: Clipboard,
    before_read: impl Fn(Reading, &str) + Send + Sync + 'static,
    pick_folder: sessions::FolderPicker,
    file: Option<PathBuf>,
    control_socket: Option<PathBuf>,
    notifier: Arc<dyn notify::Notifier>,
    undo_grace: Duration,
    found: Option<Found>,
) -> WeaveApp {
    WeaveApp::new(wake, |cx| {
        // A terminal calls this from its I/O thread. It only queues the ID of
        // the session and wakes the host.
        let (woken, inbox) = cx.channel::<SessionId>();
        let (answered, answers) = cx.channel::<Answer>();
        let (telemetry_tx, telemetry_rx) = cx.channel::<TelemetrySnapshot>();
        let (sys_tx, sys_rx) = cx.channel::<SystemMetrics>();
        // Before the sessions take it.
        let seen = seen::of_the_next_window();
        // Before all else: without its threads this window shows no tabs.
        let due = woken.clone();
        let sessions = Sessions::new_with_daemon(
            launch,
            clipboard.clone(),
            woken,
            answered,
            telemetry_tx,
            sys_tx,
            Arc::new(before_read),
            found
                .as_ref()
                .map(|(client, status)| (Arc::clone(client), status.daemon_pid)),
        );
        if let Some(error) = sessions.no_threads() {
            eprintln!("{CLI}: cannot start a thread for the tabs of {DAEMON}: {error}");
            // Not `silence`, which reads this kind of error as a time limit.
            let page = daemon_upgrade::unreachable_page(
                cx,
                daemon_upgrade::Unreachable::Silent,
                error.to_string(),
                || {
                    daemon_upgrade::relaunch();
                },
            );
            return Box::new(page) as Box<dyn Fn() -> view::V>;
        }
        let (restart_tx, restart_rx) = cx.channel::<restart_window::Done>();
        let (update_tx, update_rx) = cx.channel::<Option<(String, bool)>>();
        let (checked_tx, checked_rx) = cx.channel::<(u64, claude_scan::ScanOutcome)>();
        restart_window::install(restart_tx, checked_tx);
        restart_window::check_update(update_tx);
        let (profile_tx, profile_rx) = cx.channel::<profile_view::Reply>();
        let (hive_tx, hive_rx) = cx.channel::<hive_view::Reply>();
        let hive_link = found.as_ref().map(|(client, _)| hive_view::Link {
            socket: client.socket_path().to_owned(),
            tx: hive_tx,
            clipboard: clipboard.clone(),
            copies: Default::default(),
        });
        let (control_tx, control_rx) = cx.channel::<control::ControlEnvelope>();
        let awake = awake::Awake::of_this_window();
        let control_server = control_socket.and_then(|socket_path| {
            let (tx, commands) = (control_tx.clone(), awake.commands());
            match control::ControlServer::start(socket_path, move |envelope| {
                commands.keep(&envelope);
                tx.send(envelope);
            }) {
                Ok(server) => Some(server),
                Err(err) => {
                    eprintln!("{CLI}: control socket unavailable: {err}");
                    None
                }
            }
        });
        let record = file
            .as_ref()
            .and_then(|file| slow_record::Record::start(file.with_file_name("slow.jsonl")));
        if let Some(record) = &record {
            slow_record::watch(record);
        }
        let sessions = Rc::new(
            sessions
                .with_folder_picker(pick_folder)
                .with_control_server(control_server)
                .with_record(record.as_ref())
                .with_undo_grace(undo_grace),
        );
        // Read once, before the tabs are there. It is a small file.
        let has_file = file.is_some();
        let queue_dir = file
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let ws_file = file.clone();
        let (kept, saver) = match file {
            Some(file) => keeper(file),
            None => (None, None),
        };
        let saver = saver.map(Rc::new);
        restart_window::keep(match (&saver, has_file) {
            (Some(saver), _) => restart_window::Keep::Saver(Rc::downgrade(saver)),
            (None, true) => restart_window::Keep::Broken("changes are not saved".to_owned()),
            (None, false) => restart_window::Keep::Nothing,
        });
        let kept_tabs = kept
            .as_ref()
            .map(restart_window::tab_ids)
            .unwrap_or_default();
        let kept_for_dedupe = kept.clone();
        let status = found
            .map(|(_, status)| status)
            .filter(|_| sessions.is_daemon_connected());
        let mut rusterm = if let Some(status) = status.filter(|s| !s.sessions.is_empty()) {
            Rusterm::reattach_from_daemon(&status, &sessions, kept.as_ref())
        } else {
            let mut h = match kept {
                Some(saved) => Rusterm::restored(&saved, |path| sessions.shown_folder(path)),
                None => Rusterm::first_start(),
            };
            h.daemon_connected = sessions.is_daemon_connected();
            h.daemon_pid = sessions.daemon_pid();
            h
        };
        rusterm.panel.tx = Some(profile_tx);
        if let Some(env) = take_next_window_sign_in_env() {
            rusterm.panel.sign_in_env = env;
        }
        if let Some(clock) = take_next_window_clock() {
            rusterm.clock = clock;
        }
        let (resume_tx, watched) = cx.channel();
        rusterm.resume_tx = Some(resume_tx);
        let (notice_tx, noticed) = cx.channel();
        rusterm.notice_tx = Some(notice_tx);
        let (look_tx, looks) = cx.channel::<()>();
        let again = look_tx.clone();
        match wake::Limiter::new(resume_look::LOOK_AGAIN, move || {
            again.send(());
        }) {
            Ok(clock) => rusterm.looks.clock = Some(Box::new(move || clock.request())),
            Err(error) => eprintln!("{CLI}: no clock for the transcripts: {error}"),
        }
        rusterm.looks.desk = Some(resume_look::Desk::reading(
            resume_look::Question::read,
            move || {
                look_tx.send(());
            },
        ));
        let (sign_in_tx, signed_in) = cx.channel();
        rusterm.sign_in_tx = Some(sign_in_tx);
        rusterm.hive_link = hive_link.map(|link| hive_view::Link {
            copies: sessions.copies().clone(),
            ..link
        });
        sessions.set_font_size(rusterm.font_size);
        rusterm.holders_gone = move_view::take_ended();
        // Before the first tab of this window starts.
        sessions.apply_claude_switch(&rusterm.saved());
        let (start_tx, starts) = cx.channel();
        rusterm.starts.tx = Some(start_tx);
        // Before any tab starts a shell, repair duplicate or colon workspace names.
        unique_names::apply_first_start_repair(&mut rusterm, ws_file.as_deref(), saver.as_deref());
        rusterm.sort_out_saved_tabs(&sessions);
        rusterm.start_shown(&sessions);
        rusterm.start_next_group(&sessions);
        move_view::arrive(&mut rusterm, &sessions);
        let first = rusterm.shown_live();
        let (rush_results, versions) = cx.channel();
        rusterm.rush_results = Some(rush_results);
        rusterm.restart_error = restart_window::attach_on_arrival(
            &kept_tabs,
            restart_window::tab_ids(&rusterm.saved()),
        );
        if let Some(dir) = queue_dir {
            let wait_for_lock = restart_window::arrival().is_some();
            let loaded =
                rusterm.start_msg_queue_from_disk_wait(&dir, wait_for_lock, Instant::now());
            if !loaded.queued.is_empty()
                || !loaded.failed_unknown.is_empty()
                || !loaded.failed_rejected.is_empty()
            {
                restore_msg_history_snapshot(loaded);
            }
        }
        let (state, set_state) = signal(rusterm);
        let resume_sessions = Rc::clone(&sessions);
        cx.receive(watched, move |found| {
            slow_record::came("resume");
            while_starting((state, set_state), &resume_sessions, |h| {
                h.resume_confirmed(found, &resume_sessions);
            });
        });
        let look_sessions = Rc::clone(&sessions);
        cx.receive(looks, move |()| {
            redraws::arrived("transcripts");
            resume_look::woken((state, set_state), &look_sessions);
        });
        let start_sessions = Rc::clone(&sessions);
        cx.receive(starts, move |told| {
            let _part = part("start of a tab");
            while_starting((state, set_state), &start_sessions, |h| {
                h.heard_of_start(told, &start_sessions);
            });
            start_sessions.show(state.with(Rusterm::shown_live));
            later::run_waiting((state, set_state), &start_sessions);
        });
        let (back, came_back) = cx.channel::<later::OnWindow>();
        sessions.set_way_back(back);
        // Each workspace is read when it is first shown, and again when it has
        // another folder, so that the tab picker has something at once.
        let looking_sessions = Rc::clone(&sessions);
        let asked_looks = RefCell::new(std::collections::HashSet::new());
        effect(move || {
            let shown = state.with(|h| h.current().map(|w| (w.key.number(), w.folder.clone())));
            if shown.is_some_and(|shown| asked_looks.borrow_mut().insert(shown)) {
                let ui = Some(Rc::clone(&looking_sessions));
                quick_tabs::read_workspace((state, set_state), &ui);
            }
        });
        let back_sessions = Rc::clone(&sessions);
        cx.receive(came_back, move |then| {
            let _part = part("back from a thread");
            redraws::arrived("control command");
            then((state, set_state), &back_sessions);
            later::run_waiting((state, set_state), &back_sessions);
        });
        awake.follow((state, set_state), &sessions);
        let group_sessions = Rc::clone(&sessions);
        effect(move || {
            if state.with(|h| h.next_group_is_due(&group_sessions)) {
                set_state.update(|h| h.start_next_group(&group_sessions));
            }
        });
        let text_sessions = Rc::clone(&sessions);
        effect(move || {
            if state.with(|h| h.texts_are_due(&text_sessions)) {
                set_state.update(|h| h.move_texts(&text_sessions));
            }
            if state.with(|h| h.msg_queue_is_due(&text_sessions)) {
                set_state.update(|h| h.move_queued_messages(&text_sessions));
            }
        });
        let report_sessions = Rc::clone(&sessions);
        effect(move || {
            if let Some(report) = state.with(|h| h.newer_report(&report_sessions)) {
                set_state.update(|h| h.arrived = Some(report));
            }
        });
        cx.receive(noticed, move |told| {
            slow_record::came("notice");
            set_state.update(|h| h.told(told))
        });
        cx.receive(signed_in, move |(profile, ok): (String, bool)| {
            slow_record::came("sign in");
            set_state.update(|h| h.signed_in_answer(profile, ok));
        });
        let restart_sessions = Rc::clone(&sessions);
        cx.receive(restart_rx, move |done| {
            slow_record::came("update");
            restart_window::finish(done, (state, set_state), &restart_sessions)
        });
        cx.receive(update_rx, move |offer: Option<(String, bool)>| {
            slow_record::came("update");
            set_state.update(|h| {
                h.update_needs_stop = offer.as_ref().is_some_and(|o| o.1);
                h.update_build = offer.map(|o| o.0);
            })
        });
        let (history_tx, history_rx) = cx.channel();
        let (select, requests) = std::sync::mpsc::channel();
        let history_dir = sessions.rush_runtime_dir();
        std::thread::spawn(move || {
            rush_bridge::history_worker(&history_dir, requests, |row| {
                history_tx.send(row);
            })
        });
        let last = std::cell::Cell::new(None);
        effect(move || {
            let next = state.with(|h| h.telemetry_open.then_some(h.history_minutes));
            if last.replace(next) != next {
                let _ = select.send(next);
            }
        });
        cx.receive(history_rx, move |(n, value)| {
            slow_record::came("telemetry history");
            if state.with(|h| h.telemetry_open && h.history_minutes == n && h.history != value) {
                set_state.update(|h| h.history = value);
            }
        });
        cx.receive(versions, move |(query, version)| {
            slow_record::came("rush version");
            // Closing and reopening settings can leave an earlier probe in flight.
            if state.with(|h| h.app_settings_open && h.rush_query == query) {
                set_state.update(|h| h.rush_version = version);
            }
        });
        let (ticked, ticks) = cx.channel::<()>();
        let ticker = inspector::Ticker::start(move || {
            ticked.send(());
        });
        let (counted, counts) = cx.channel::<(PathBuf, Option<inspector::Changes>)>();
        let counter = inspector::ChangesWorker::start(move |folder, changes| {
            counted.send((folder, changes));
        });
        counter.watch(&seen);
        // The lookup reads the disk on a thread of its own, and wakes the window
        // when there is another line.
        let (woke, wakes) = cx.channel::<()>();
        let pulls = Rc::new(pull_line::PullWorker::start(
            pull_line::settings(),
            move || {
                let _ = woke.send(());
            },
        ));
        let asked_key = RefCell::new(None::<pull_line::Key>);
        let asking = Rc::clone(&pulls);
        effect(move || {
            let _part = part("pull request");
            let key = state.with(Rusterm::pull_key);
            if *asked_key.borrow() != key {
                asked_key.replace(key.clone());
                let line = asking.want(key.clone());
                set_state.update(move |h| pull_line::show_answer(h, key, line));
            }
        });
        cx.receive(wakes, move |()| {
            let _part = part("pull request");
            redraws::arrived("pull request");
            let key = state.with(Rusterm::pull_key);
            let line = key.as_ref().and_then(|key| pulls.known(key));
            if line.is_some() && state.with(|h| h.pull_line != line) {
                set_state.update(move |h| pull_line::show_answer(h, key, line));
            }
        });
        let asked_tick = std::cell::Cell::new(None);
        let asked_folder = RefCell::new(None::<PathBuf>);
        effect(move || {
            let (tick, folder) = state.with(|h| (h.next_tick(), h.counted_folder()));
            if asked_tick.replace(tick) != tick {
                ticker.at(tick);
            }
            if *asked_folder.borrow() != folder {
                asked_folder.replace(folder.clone());
                counter.want(folder);
            }
        });
        start_claude_view::watch(cx, state, set_state, &sessions);
        process_page::watch(state, Rc::clone(&sessions));
        messages_view::watch(cx, state, set_state);
        context_view::watch(cx, state, set_state);
        cx.receive(ticks, move |()| {
            redraws::arrived("elapsed time");
            set_state.update(|_| {});
        });
        cx.receive(counts, move |(folder, changes)| {
            redraws::arrived("changed files");
            set_state.update(|h| match changes {
                Some(changes) => {
                    h.changes.insert(folder, changes);
                }
                None => {
                    h.changes.remove(&folder);
                }
            });
        });
        if sessions.is_daemon_connected() {
            // Covers non-focused RPC opens, reattach and background tabs too.
            let nudge_sessions = Rc::clone(&sessions);
            let last_flags = RefCell::new(None);
            effect(move || {
                let next = state.with(|h| {
                    let switches = (h.features.judge, h.auto_nudge_sync_payload());
                    (switches, ask::window::live_panels(h))
                });
                if last_flags.borrow().as_ref() != Some(&next) {
                    last_flags.replace(Some(next.clone()));
                    let ((judge, (global, sessions)), asking) = next;
                    nudge_sessions.set_asking(asking);
                    nudge_sessions.set_judge(judge);
                    nudge_sessions.sync_auto_nudge(global, sessions);
                }
            });
            // The first one too: the first frame does not wait for rustermd.
            let layout_sessions = Rc::clone(&sessions);
            effect(move || {
                let _part = part(concat!("layout for ", crate::names::daemon!()));
                layout_sessions.save_daemon_layout(state.with(Rusterm::daemon_layout));
            });
        }
        if let Some(saver) = saver {
            // Runs after every change, but only forwards to the background
            // Saver when the persisted workspace/tab state actually changed.
            let last = std::cell::RefCell::new(kept_for_dedupe);
            effect(move || {
                let _part = part("save");
                let next = state.with(|rusterm| next_if_changed(&mut last.borrow_mut(), rusterm));
                if let Some(next) = next {
                    saver.save(next);
                }
            });
        }
        // Output can arrive far more often than the window draws.
        cx.wake_on_redraw();
        redraws::watch(cx);

        let woken_sessions = Rc::clone(&sessions);
        let notify_tracker = Rc::new(std::cell::RefCell::new(
            notify::NotificationTracker::waking(move |id| {
                due.send(id);
            }),
        ));
        let notify_sink = Arc::clone(&notifier);
        let heard = Rc::new(move |id| {
            let _part = part("tab news");
            // A closed or parked session may still have a wake on the way.
            let Some(live) = woken_sessions.live(id) else {
                redraws::arrived("closed tab");
                woken_sessions.reap_expired_parked(Instant::now());
                notify_tracker.borrow_mut().forget(id);
                return;
            };
            // Only rebuild `CellGrid` for the currently displayed tab. Hidden
            // tabs refresh on demand when switched back into view.
            let shown = state.with(|rusterm| rusterm.shown_live() == Some(id));
            redraws::arrived(if shown { "shown tab" } else { "hidden tab" });
            if shown {
                live.refresh();
                // The answer of a search can arrive with a wake.
                let matched = live.search_count();
                if state.with(|h| h.search_open && h.search_match != matched) {
                    set_state.update(|h| h.search_match = matched);
                }
            }
            if state.with(|h| h.panel.login == Some(id)) {
                if let Some(exit) = live.exit() {
                    profile_view::finish_login(
                        (state, set_state),
                        &woken_sessions,
                        exit == ExitStatus::Code(0),
                    );
                }
                return;
            }
            if woken_sessions.is_tty(id) {
                if let Some(exit) = live.exit() {
                    tty::finish((state, set_state), &woken_sessions, id, Some(exit));
                }
                return;
            }
            woken_sessions.sync_claude(id);
            let path = live.folder();
            let branch = live.branch();
            // Most wakes are for output, and change nothing of the window.
            if state.with(|rusterm| rusterm.is_elsewhere(id, &path, branch.as_deref())) {
                let folder = woken_sessions.shown_folder(&path);
                set_state.update(|rusterm| {
                    rusterm.in_owner(id, |h| h.session_moved(id, path, folder, branch))
                });
            }
            let (exit, report) = live.program_status();
            if exit.is_some() {
                tty::cancel_children((state, set_state), &woken_sessions, id);
            }
            let claude_info = live.claude_session();
            if state.with(|h| h.asks.is_stopped(id)) {
                let seq = live.transport().user_input_seq();
                if state.with(|h| h.asks.stopped_before(id, seq)) {
                    set_state.update(|h| {
                        ask::window::check_stopped_input(h, id, seq);
                    });
                }
            }
            let nudge_notice = woken_sessions.take_auto_nudge_notice(id);
            if nudge_notice.is_some()
                || notify_tracker.borrow().is_due(id, Instant::now())
                || state.with(|h| notify_tracker.borrow().is_news(id, h.asks.of(id).is_some()))
                || state.with(|rusterm| {
                    rusterm.is_outdated(id, exit, report.as_ref(), claude_info.as_ref())
                })
            {
                let mut pending = None;
                let daemon_lost = woken_sessions.daemon_unreachable();
                set_state.update(|rusterm| {
                    let active = rusterm.profile_index;
                    rusterm.in_owner(id, |rusterm| {
                        let keep_claude = daemon_lost
                            || rusterm.quit_confirmed
                            || woken_sessions.claude_unknown(id);
                        rusterm.session_changed(
                            id,
                            exit,
                            report.as_ref(),
                            claude_info.as_ref(),
                            keep_claude,
                        );
                        if let Some(notice) = nudge_notice {
                            if let Some(session) = rusterm.live_session(id) {
                                session.auto_nudge_notice = Some(notice);
                            }
                        }
                        let background = active != rusterm.profile_index;
                        let name = rusterm.profile.name.clone();
                        let is_active = !background && rusterm.shown_live() == Some(id);
                        let which = rusterm.workspace_of_a_shared_name(id).map(str::to_owned);
                        if let Some(session) = rusterm.live_session(id) {
                            let mut tracker = notify_tracker.borrow_mut();
                            if notify::os_notifications_enabled() {
                                tracker.set_window_focused(notify::app_is_active());
                            }
                            pending =
                                tracker.check(id, is_active, session, std::time::Instant::now());
                            if let Some(n) = &mut pending {
                                if let Some(which) = which {
                                    n.body = format!("{which} · {}", n.body);
                                }
                                if background {
                                    n.title = format!("{APP} · {name}");
                                    let shown = session.shown_status().label();
                                    n.body = format!("Session · {shown}");
                                } else if rusterm.profiles.len() > 1 {
                                    n.title = format!("{name} · {}", n.title);
                                }
                            }
                        }
                    });
                });
                if let Some(notification) = pending {
                    notify_sink.send(&notification);
                }
            }
            take_agy((state, set_state), &live, id);
            if state.with(|rusterm| rusterm.is_starting(id)) {
                while_starting((state, set_state), &woken_sessions, |_| {});
            }
            stop_check::settle((state, set_state), &woken_sessions, id);
        });
        let (details, hears) = (Rc::clone(&sessions), Rc::clone(&heard));
        cx.receive(inbox, move |id| {
            // Taken first: this tab can be one of them.
            let others = details.take_details();
            others
                .into_iter()
                .filter(|&other| other != id)
                .for_each(&*hears);
            hears(id);
        });
        let (stopped_tx, stopped_rx) = cx.channel::<Result<(), String>>();
        stop_check::hear_stops(stopped_tx);
        let quitting = Rc::clone(&sessions);
        cx.receive(stopped_rx, move |result| {
            slow_record::came("stop check");
            stop_check::stopped((state, set_state), &quitting, result);
        });
        let checking = Rc::clone(&sessions);
        cx.receive(checked_rx, move |(seq, outcome)| {
            slow_record::came("stop check");
            stop_check::checked((state, set_state), &checking, seq, outcome);
        });
        let asked = Rc::clone(&sessions);
        cx.receive(answers, move |answer| {
            let _part = part("answer");
            redraws::arrived("answer");
            take_answer((state, set_state), &asked, answer)
        });
        cx.receive(telemetry_rx, move |mut snapshot| {
            let _part = part("telemetry");
            redraws::arrived("telemetry");
            set_state.update(|rusterm| {
                rusterm.wanted.correct(&mut snapshot);
                rusterm.telemetry = Some(snapshot);
            });
        });
        cx.receive(profile_rx, move |reply| {
            slow_record::came("profile");
            set_state.update(|h| profile_view::receive(h, reply))
        });
        cx.receive(hive_rx, move |reply| {
            let _part = part("hive");
            redraws::arrived("hive");
            set_state.update(|rusterm| hive_view::receive(rusterm, reply));
        });
        let reap_sessions = Rc::clone(&sessions);
        let (looks, asked_looks) = (Rc::clone(&heard), Rc::clone(&heard));
        cx.receive(sys_rx, move |snapshot| {
            let _part = part("metrics");
            redraws::arrived("system metrics");
            reap_sessions.reap_expired_parked(Instant::now());
            reap_sessions.take_details().into_iter().for_each(&*heard);
            set_state.update(|rusterm| {
                rusterm.sys_metrics = Some(snapshot);
                hive_view::refresh_if_open(rusterm);
            });
        });
        let gone_sessions = Rc::clone(&sessions);
        let (gone_tx, gone_rx) = cx.channel::<Vec<SessionId>>();
        cx.receive(gone_rx, move |gone| {
            let _part = part("question whose tab is gone");
            redraws::arrived("question");
            ask::window::close_orphans((state, set_state), &gone_sessions, gone);
            ask::window::take_news((state, set_state))
                .into_iter()
                .for_each(&*looks);
        });
        effect(move || {
            let gone = state.with(|h| match h.asks.has_state() {
                false => Vec::new(),
                true => ask::window::orphans(h),
            });
            if !gone.is_empty() {
                gone_tx.send(gone);
            }
        });
        let (answered_tx, answered_rx) = cx.channel::<(SessionId, u64)>();
        sessions.hear_answered(answered_tx);
        cx.receive(answered_rx, move |line| {
            let _part = part("time of a question");
            redraws::arrived("question");
            ask::window::time_is_over((state, set_state), line);
        });
        let ctl_sessions = Rc::clone(&sessions);
        cx.receive(control_rx, move |envelope| {
            let _part = part(slow_record::control_part(&envelope.request.method));
            redraws::arrived("control command");
            handle_control_request((state, set_state), &ctl_sessions, envelope);
            // A question came or went: the tab says it at once.
            ask::window::take_news((state, set_state))
                .into_iter()
                .for_each(&*asked_looks);
        });
        let fitted = Rc::clone(&sessions);
        cx.cell_grid_fit_changed(move |node, fit| fitted.fit(node, fit));
        Box::new(view_of(cx, (state, set_state), Some(sessions), first))
    })
}

/// Returns the new [`Saved`] snapshot only when it differs from `last`,
/// avoiding redundant background `Saver` traffic on transient UI/status updates.
fn next_if_changed(last: &mut Option<Saved>, rusterm: &Rusterm) -> Option<Saved> {
    let next = rusterm.saved();
    if last.as_ref() == Some(&next) {
        return None;
    }
    *last = Some(next.clone());
    Some(next)
}

#[cfg(test)]
fn apply_wake_for_test(rusterm: &mut Rusterm, id: SessionId, live: &live::Live) {
    if rusterm.shown_live() == Some(id) {
        live.refresh();
    }
    let path = live.folder();
    let branch = live.branch();
    if rusterm.is_elsewhere(id, &path, branch.as_deref()) {
        let folder = path.display().to_string();
        rusterm.session_moved(id, path, folder, branch);
    }
    let (exit, report) = (live.exit(), live.status());
    let claude_info = live.claude_session();
    if rusterm.is_outdated(id, exit, report.as_ref(), claude_info.as_ref()) {
        rusterm.session_changed(id, exit, report.as_ref(), claude_info.as_ref(), false);
    }
}

/// What `file` holds, and what writes it from now on. A file that must stay
/// as it is gets no writer.
fn keeper(file: PathBuf) -> (Option<Saved>, Option<Saver>) {
    let kept = match store::load(&file) {
        Loaded::Nothing => None,
        Loaded::Saved(saved) => {
            warn_profile_roles(&saved);
            Some(saved)
        }
        Loaded::Legacy(saved) => {
            warn_profile_roles(&saved);
            let saver = Saver::migrate(file, &saved)
                .map_err(|e| {
                    eprintln!("{CLI}: cannot migrate workspaces, changes are not saved: {e}")
                })
                .ok();
            return (Some(saved), saver);
        }
        Loaded::LeaveAlone(reason) => {
            eprintln!("{CLI}: {} {reason}; changes are not saved", file.display());
            return (None, None);
        }
    };
    let saver = Saver::new(file, kept.clone())
        .map_err(|error| eprintln!("{CLI}: changes are not saved: {error}"))
        .ok();
    (kept, saver)
}

fn view_of(
    cx: &mut Setup,
    (state, set_state): (ReadSignal<Rusterm>, WriteSignal<Rusterm>),
    ui: Ui,
    first: Option<SessionId>,
) -> impl Fn() -> view::V {
    if let Some(sessions) = &ui {
        let (flushed, answers) = cx.channel::<restart_window::Flushed>();
        restart_window::hear_flushes(flushed);
        let writing = Rc::clone(sessions);
        cx.receive(answers, move |answer| {
            slow_record::came("stop check");
            stop_check::flushed((state, set_state), &writing, answer);
        });
    }
    cx.title(window_title(instance_name()));
    let focus_queue: FocusQueue = Rc::new(RefCell::new(None));
    let strip = state.with(|rusterm| rusterm.strip_ctl.clone());
    let reveal_queue = Rc::clone(&focus_queue);
    let last = RefCell::new(None);
    effect(move || {
        let selection = state.with(|a| {
            (
                a.profile_index,
                a.selected,
                a.filter.clone(),
                a.profile.compact,
                a.window.1,
            )
        });
        if last.borrow().as_ref() != Some(&selection) {
            if let Some(queue) = &*reveal_queue.borrow() {
                queue.reveal(&format!("workspace-{}", selection.1));
            }
            last.replace(Some(selection));
        }
    });
    let attach_strip = strip.clone();
    let attach_ui = ui.clone();
    let attached_queue = Rc::clone(&focus_queue);
    cx.attach_queue(move |queue| {
        attach_strip.attach(queue.clone());
        queue.reveal(&format!("workspace-{}", state.with(|h| h.selected)));
        if let Some(sessions) = &attach_ui {
            sessions.attach(queue.clone());
            sessions.focus(first);
        }
        *attached_queue.borrow_mut() = Some(queue);
    });
    let geo_strip = strip.clone();
    cx.node_geometry_changed(
        [
            "tabs",
            "selected-tab-bounds",
            "inspector-scroll",
            "ask-panel-top",
            "ask-panel-bottom",
            "ask-extras",
            "ask-question-head",
            "ask-option-0",
            "ask-row-0",
        ],
        move |id, geo| {
            if let Some(changed) = inspector::geometry_changed((state, set_state), id, geo) {
                return changed;
            }
            let (workspace, moves, current_fade) =
                state.with(|rusterm| (rusterm.selected, rusterm.moves, rusterm.strip_fade));
            let Some(fade) = geo_strip.geometry_changed(id, geo, workspace, moves) else {
                return false;
            };
            if fade != current_fade {
                set_state.update(|rusterm| rusterm.strip_fade = fade);
                return true;
            }
            false
        },
    );
    let sized = ui.clone();
    cx.viewport_changed(move |width, height| {
        if let Some(sessions) = &sized {
            sessions.set_viewport(width, height);
        }
        let changed = state.with(|rusterm| rusterm.window != (width, height));
        if changed {
            set_state.update(|rusterm| {
                let was_wide = rusterm.inspector_fits();
                rusterm.window = (width, height);
                let is_wide = rusterm.inspector_fits();
                // Auto-collapse overlay when crossing the wide/narrow threshold,
                // keeping `inspector_open` intact for docked wide mode.
                if was_wide != is_wide {
                    rusterm.inspector_overlay_open = false;
                    rusterm.cancel_section_drag();
                }
            });
        }
        changed
    });
    let close_ui = ui.clone();
    let decide = move || {
        // Closing now could end the process before the stop is sent.
        if state.with(|h| h.restart_ask.as_ref().is_some_and(|ask| ask.stopping)) {
            return CloseDecision::Cancel;
        }
        if state.with(|rusterm| rusterm.quit_confirmed) {
            return CloseDecision::Allow;
        }
        let Some(sessions) = &close_ui else {
            return CloseDecision::Allow;
        };
        if state.with(|h| h.panel.login.is_some()) {
            profile_view::finish_login((state, set_state), sessions, false);
            return CloseDecision::Cancel;
        }
        // The stop that is being checked has the window.
        if state.with(|h| matches!(&h.restart_ask, Some(ask) if ask.stop == stop_check::Stop::Quit))
        {
            return CloseDecision::Cancel;
        }
        // A shell that is asked for runs on in rustermd, too.
        let live_sessions = sessions.live_session_count()
            + sessions.shells_on_the_way()
            + state.with(Rusterm::asked_shells);
        if live_sessions == 0 {
            let end = Instant::now() + resume_look::AT_THE_END;
            sessions.flush();
            resume_look::last_answers((state, set_state), sessions, end);
            set_state.update(|h| {
                profile_view::cancel_all_checks(h);
                h.tabs_end(true);
            });
            return CloseDecision::Allow;
        }
        let daemon_connected = sessions.is_daemon_connected();
        let daemon_pid = sessions.daemon_pid();
        set_state.update(|rusterm| {
            rusterm.tab_list = false;
            rusterm.picker = None;
            rusterm.form = None;
            rusterm.quit_dialog = Some(QuitDialog {
                live_sessions,
                daemon_connected,
                daemon_pid,
            });
        });
        CloseDecision::Cancel
    };
    let quit_ui = ui.clone();
    cx.close_requested(move || {
        let decision = decide();
        if matches!(decision, CloseDecision::Allow) {
            set_state.update(|h| {
                if let Err(err) = h.msg_queue.flush_persist() {
                    eprintln!("{CLI}: could not save queued messages before closing: {err}");
                }
                h.log_lost_texts();
            });
            if let Some(sessions) = &quit_ui {
                sessions.drop_all_kept(typed_ahead::WINDOW_ENDED);
            }
        }
        decision
    });
    let shortcut_ui = ui.clone();
    let shortcut_focus = Rc::clone(&focus_queue);
    cx.shortcuts(move || shortcuts(state, set_state, &shortcut_ui, &shortcut_focus));
    move || {
        state.with(|rusterm| {
            if let Some(sessions) = ui.as_ref().filter(|_| rusterm.terminal_is_covered()) {
                sessions.forget_held(rusterm.shown_live());
            }
            match &rusterm.arrived {
                Some(arrived) => move_view::arrived_view(
                    &names::CURRENT,
                    arrived,
                    rusterm.window,
                    show_tabs(set_state, &ui),
                    dialog::quit_dialog(rusterm, (state, set_state), &ui)
                        .into_iter()
                        .chain(dialog::restart_ask(rusterm, (state, set_state), &ui)),
                ),
                None => view::window(rusterm, (state, set_state), &ui),
            }
        })
    }
}

/// "Show my tabs" of the report.
fn show_tabs(set_state: WriteSignal<Rusterm>, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        set_state.update(|rusterm| {
            rusterm.arrived = None;
            shown = rusterm.shown_live();
        });
        move_view::report_was_seen();
        if let Some(sessions) = &ui {
            sessions.focus(shown);
        }
    })
}

pub(crate) fn close_quit_dialog((_, set_state): Shared, sessions: &Rc<Sessions>) {
    let mut shown = None;
    set_state.update(|rusterm| {
        rusterm.quit_dialog = None;
        shown = rusterm.shown_live();
    });
    sessions.focus(shown);
}

pub(crate) fn quit_detach(state: Shared, sessions: &Rc<Sessions>) {
    apply_details(state, sessions);
    // The tabs run on in rustermd, and get what was typed last. The disk has
    // the same time to say which conversations they have, less a little for the
    // layout with them.
    let end = Instant::now() + resume_look::AT_THE_END;
    sessions.flush();
    resume_look::last_answers(state, sessions, end);
    // The next window sees the others again. Without rustermd nothing runs on.
    let ends = resume_look::tabs_end_with_window(sessions);
    state.1.update(|rusterm| {
        rusterm.quit_dialog = None;
        rusterm.quit_confirmed = true;
        if ends {
            rusterm.tabs_end(true);
        }
    });
    // The effect that sends the layout runs only after this.
    sessions.save_daemon_layout(state.0.with(Rusterm::daemon_layout));
    // Not `flush`, which would begin another second.
    sessions.flush_rest();
    end_window(state, sessions);
}

/// Closes the window without a close request, so what that would log is logged
/// here.
pub(crate) fn end_window((_, set_state): Shared, sessions: &Sessions) {
    set_state.update(|h| {
        if let Err(err) = h.msg_queue.flush_persist() {
            eprintln!("{CLI}: could not save queued messages before closing: {err}");
        }
        h.log_lost_texts();
    });
    sessions.drop_all_kept(typed_ahead::WINDOW_ENDED);
    sessions.close_window();
}

/// The `agy` of the tab, when the scan says something else of it (#412).
fn take_agy((_, set_state): Shared, live: &live::Live, id: SessionId) {
    let (exit, report) = live.program_status();
    let app = report.as_ref().and_then(|report| report.app.as_deref());
    if let Some(look) = live.agy_news(app) {
        set_state.update(|rusterm| {
            rusterm.in_owner(id, |h| h.agy_seen(id, exit, report.as_ref(), &look));
        });
    }
}

/// Takes what no wake has brought yet, before the state is saved for good.
pub(crate) fn apply_details(state: Shared, sessions: &Rc<Sessions>) {
    for id in sessions.take_details() {
        apply_claude(state, sessions, id);
    }
}

/// Applies what is known of the Claude of one tab, as its wake does.
pub(crate) fn apply_claude((state, set_state): Shared, sessions: &Rc<Sessions>, id: SessionId) {
    let Some(live) = sessions.live(id) else {
        return;
    };
    let (exit, report) = live.program_status();
    let claude = live.claude_session();
    let agy = live.agy_look();
    let lost = sessions.daemon_unreachable() || state.with(|h| h.quit_confirmed);
    let keep = lost || sessions.claude_unknown(id);
    set_state.update(|rusterm| {
        rusterm.in_owner(id, |h| {
            h.session_changed(id, exit, report.as_ref(), claude.as_ref(), keep);
            if !lost {
                h.agy_seen(id, exit, report.as_ref(), &agy);
            }
        });
    });
}

/// An action that applies one change to the state.
fn change(state: WriteSignal<Rusterm>, apply: impl Fn(&mut Rusterm) + 'static) -> Action {
    action(move || state.update(|rusterm| apply(rusterm)))
}

/// The search bar and the telemetry panel of the shown tab. Another profile
/// closes them in the state, and the sessions have to know.
#[derive(Default)]
pub(crate) struct Panels {
    tab: Option<SessionId>,
    search: bool,
    telemetry: bool,
}

impl Panels {
    pub(crate) fn open_in(rusterm: &Rusterm) -> Self {
        Self {
            tab: rusterm.shown_live(),
            search: rusterm.search_open,
            telemetry: rusterm.telemetry_open,
        }
    }

    /// Those that are not open in `rusterm` any more.
    pub(crate) fn closed_in(self, rusterm: &Rusterm) -> Self {
        Self {
            search: self.search && !rusterm.search_open,
            telemetry: self.telemetry && !rusterm.telemetry_open,
            ..self
        }
    }

    /// Clears the search marks and ends the sampling for the panel.
    pub(crate) fn end(&self, sessions: &Sessions) {
        if self.telemetry {
            sessions.set_telemetry_open(false);
        }
        if self.search {
            if let Some(live) = self.tab.and_then(|id| sessions.live(id)) {
                live.clear_search();
            }
        }
    }
}

/// Applies `apply`. When the terminal of the shown tab comes in place of
/// "Starting this tab…", it gets the keyboard, unless something else has it.
fn while_starting(
    (state, set_state): Shared,
    sessions: &Sessions,
    apply: impl FnOnce(&mut Rusterm),
) {
    let before = state.with(Rusterm::shown_is_starting);
    set_state.update(|h| {
        apply(h);
        h.settle_starts(sessions);
    });
    let free = state.with(|h| {
        !h.shown_is_starting()
            && !h.has_modal_open()
            && !h.filter_focused.get()
            && (!h.search_open || sessions.start_has_keyboard.get())
    });
    if before && free {
        sessions.focus(state.with(Rusterm::shown_live));
    }
    // `show` had no terminal yet to search in.
    let found = state.with(|h| {
        let arrived = before && !h.shown_is_starting() && h.search_open;
        let live = sessions.live(h.shown_live().filter(|_| arrived)?)?;
        Some(live.set_search(&h.search_query))
    });
    if let Some(found) = found {
        set_state.update(|h| h.search_match = found);
    }
}

/// Applies `apply`, and then gives the keyboard to the terminal that is shown.
fn show(state: WriteSignal<Rusterm>, ui: &Ui, apply: impl FnOnce(&mut Rusterm)) {
    let mut previous = None;
    let mut shown = None;
    let mut search_query = None;
    let mut closed = Panels::default();
    state.update(|rusterm| {
        previous = rusterm.shown_live();
        let panels = Panels::open_in(rusterm);
        let before = (
            rusterm.selected,
            rusterm.current().map(|w| (w.selected, w.sessions.len())),
        );
        apply(rusterm);
        // The tab of a profile that is not in view is not shown.
        if let Some(sessions) = ui.as_ref().filter(|ui| !ui.background_request.get()) {
            rusterm.start_shown(sessions);
        }
        rusterm.end_lost_name_edit();
        rusterm.moves += 1;
        rusterm.filter_focused.set(false);
        let after = (
            rusterm.selected,
            rusterm.current().map(|w| (w.selected, w.sessions.len())),
        );
        if before == after {
            rusterm
                .strip_ctl
                .reveal_now(rusterm.selected, rusterm.moves);
        }
        shown = rusterm.shown_live();
        closed = panels.closed_in(rusterm);
        if rusterm.search_open && shown != previous {
            search_query = Some(rusterm.search_query.clone());
            rusterm.search_match = (0, 0);
        }
    });
    if let Some(sessions) = ui {
        closed.end(sessions);
        if let Some(query) = search_query {
            if let Some(prev_live) = previous.and_then(|id| sessions.live(id)) {
                prev_live.clear_search();
            }
            if let Some(next_live) = shown.and_then(|id| sessions.live(id)) {
                let matched = next_live.set_search(&query);
                state.update(|rusterm| rusterm.search_match = matched);
            }
        }
        sessions.focus(shown);
    }
}

/// An action that changes which session is shown.
fn select(state: WriteSignal<Rusterm>, ui: &Ui, apply: impl Fn(&mut Rusterm) + 'static) -> Action {
    let ui = ui.clone();
    action(move || show(state, &ui, &apply))
}

/// An action that shows the workspace at `index`, counted over all of them
/// whatever the filter hides. It does nothing, and leaves the keyboard where
/// it is, when there is none.
fn select_workspace_at(
    state: ReadSignal<Rusterm>,
    set_state: WriteSignal<Rusterm>,
    ui: &Ui,
    index: usize,
) -> Action {
    let ui = ui.clone();
    action(move || {
        if state.with(|rusterm| index < rusterm.workspaces.len()) {
            show(set_state, &ui, |rusterm| rusterm.select_workspace(index));
        }
    })
}

/// Opens the "New workspace" dialog and immediately lists initial folders.
pub(crate) fn open_workspace_dialog((_, set_state): Shared, sessions: &Sessions) {
    set_state.update(|rusterm| {
        rusterm.tab_list = false;
        rusterm.tab_menu = None;
        rusterm.workspace_menu = None;
        rusterm.workspace_sort_menu = false;
        let return_focus_to = rusterm
            .filter_focused
            .get()
            .then(|| "workspace-filter".to_owned());
        rusterm
            .form
            .get_or_insert_with(|| Form::with_return_focus(return_focus_to));
    });
    sessions.list(String::new());
}

/// Opens the "Workspace settings" dialog pre-filled with the selected
/// workspace's folder and name, and immediately lists matching folders.
pub(crate) fn open_workspace_settings(shared: Shared, ui: &Ui) -> Action {
    open_workspace_settings_for(shared, ui, None)
}

/// Opens the "Workspace settings" dialog for `target_index` (or the selected
/// workspace when `None`).
pub(crate) fn open_workspace_settings_for(
    (_, set_state): Shared,
    ui: &Ui,
    target_index: Option<usize>,
) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut initial = None;
        let mut own_folder = None;
        set_state.update(|rusterm| {
            let index = target_index.unwrap_or(rusterm.selected);
            let Some(workspace) = rusterm.workspaces.get(index) else {
                return;
            };
            let home = ui
                .as_ref()
                .and_then(|s| s.home().map(Path::to_path_buf))
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
            let folder = match (&workspace.folder, &ui) {
                (Some(path), Some(sessions)) => sessions.shown_folder(path),
                (Some(path), None) => folder::shown(path, home.as_deref()),
                (None, _) => {
                    if home.is_some() {
                        "~".to_owned()
                    } else {
                        String::new()
                    }
                }
            };
            let name = workspace.name.clone();
            let ws_key = workspace.key.number();
            let layout = workspace.worktree_layout;
            own_folder.clone_from(&workspace.folder);
            let return_focus_to = rusterm
                .filter_focused
                .get()
                .then(|| "workspace-filter".to_owned());
            initial = Some(folder.clone());
            rusterm.tab_list = false;
            rusterm.tab_menu = None;
            rusterm.workspace_menu = None;
            rusterm.workspace_sort_menu = false;
            rusterm.form = Some(Form::for_edit(
                ws_key,
                folder,
                name,
                layout,
                return_focus_to,
            ));
        });
        if let (Some(sessions), Some(text)) = (&ui, initial) {
            sessions.list(text);
            if let Some(folder) = own_folder {
                sessions.find_checkout(folder);
            }
        }
    })
}

/// Opens the native folder chooser for the workspace dialog.
pub(crate) fn browse_workspace_folder((state, _): Shared, ui: &Ui) {
    let Some(sessions) = ui else {
        return;
    };
    let Some(text) = state.with(|rusterm| rusterm.form.as_ref().map(|form| form.folder.clone()))
    else {
        return;
    };
    let initial_dir = new_workspace::initial_pick_dir(&text, sessions.home());
    sessions.pick_folder(initial_dir);
}

/// Takes the text of the Folder field, and asks which folders match it.
fn type_folder((_, set_state): Shared, ui: &Ui, text: String) {
    if let Some(sessions) = ui {
        sessions.list(text.clone());
    }
    set_state.update(|rusterm| {
        if let Some(form) = &mut rusterm.form {
            if form.name.is_none() {
                form.name_error = None;
            }
            form.type_folder(text);
        }
    });
}

/// Takes a folder from keyboard completion. Typing goes on at its end.
fn take_folder((_, set_state): Shared, ui: &Ui, path: String) {
    if let Some(sessions) = ui {
        sessions.list(path.clone());
    }
    set_state.update(|rusterm| {
        if let Some(form) = &mut rusterm.form {
            if form.name.is_none() {
                form.name_error = None;
            }
            form.take_folder(path);
        }
    });
    if let Some(sessions) = ui {
        sessions.focus_node(new_workspace::FOLDER_FIELD);
        sessions.move_caret_to_end(new_workspace::FOLDER_FIELD);
    }
}

/// Selects a folder (from clicking a row or picking via Finder), lists its
/// child folders for immediate drill-down, and moves focus + caret to the end
/// of the Folder field.
fn browse_into_folder((_, set_state): Shared, ui: &Ui, path: String) {
    if let Some(sessions) = ui {
        sessions.list_inside(path.clone());
    }
    set_state.update(|rusterm| {
        if let Some(form) = &mut rusterm.form {
            if form.name.is_none() {
                form.name_error = None;
            }
            form.take_folder(path);
        }
    });
    if let Some(sessions) = ui {
        sessions.focus_node(new_workspace::FOLDER_FIELD);
        sessions.move_caret_to_end(new_workspace::FOLDER_FIELD);
    }
}

/// Steps the highlighted folder row in the workspace dialog.
pub(crate) fn choose_folder((_, set_state): Shared, ui: &Ui, forward: bool) {
    let mut chosen = None;
    set_state.update(|rusterm| {
        if let Some(form) = &mut rusterm.form {
            form.choose(forward);
            chosen = form.chosen();
        }
    });
    if let (Some(sessions), Some(index)) = (ui, chosen) {
        sessions.scroll_to_child_top("folder-list", &format!("folder-row-{index}"));
    }
}

/// Closes the dialog and restores keyboard focus to the filter or terminal.
fn close_workspace_dialog((_, set_state): Shared, ui: &Ui) {
    // Not a move of the user: a strip that was scrolled stays.
    let mut shown = None;
    let mut restore = None;
    set_state.update(|rusterm| {
        restore = rusterm.form.take().and_then(|form| form.return_focus_to);
        shown = rusterm.shown_live();
    });
    if let Some(sessions) = ui {
        if let Some(id) = restore {
            sessions.focus_node(&id);
        } else {
            sessions.focus(shown);
        }
    }
}

/// Create/Save, or Enter: the folder is looked at first.
fn submit_workspace((state, set_state): Shared, ui: &Ui) {
    match ui {
        Some(sessions) => {
            set_state.update(|rusterm| {
                // One look at a time: a second submit while it goes on adds nothing.
                if rusterm
                    .form
                    .as_ref()
                    .is_none_or(|form| form.checking || form.name_error.is_some())
                {
                    return;
                }
                let explicit = rusterm.form.as_ref().and_then(|form| {
                    let raw = form
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)?;
                    let editing_idx = form.editing.and_then(|key| {
                        rusterm
                            .workspaces
                            .iter()
                            .position(|ws| ws.key.number() == key)
                    });
                    let editing = editing_idx.map(|wi| (rusterm.profile_index, wi));
                    let current = editing_idx
                        .and_then(|wi| rusterm.workspaces.get(wi))
                        .map(|ws| ws.name.clone());
                    Some((raw, editing, current))
                });
                if let Some((raw, editing, current)) = explicit {
                    let taken =
                        unique_names::taken_workspaces(rusterm, rusterm.profile_index, editing);
                    if let Err(msg) =
                        unique_names::decide_workspace_given(&taken, &raw, current.as_deref())
                    {
                        if let Some(form) = &mut rusterm.form {
                            form.name_error = Some(msg);
                            form.checking = false;
                        }
                        return;
                    }
                }
                if let Some(form) = rusterm.form.as_mut() {
                    form.error = None;
                    form.checking = true;
                    sessions.check(form.folder.clone());
                }
            });
        }
        None => {
            // Sample mode (no background checker thread): validate synchronously
            // when editing workspace settings.
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let check = state.with(|rusterm| {
                let form = rusterm.form.as_ref()?;
                let ws_key = form.editing?;
                Some((ws_key, form.folder.clone()))
            });
            let Some((ws_key, text)) = check else {
                return;
            };
            match new_workspace::usable(&text, home.as_deref()) {
                Ok(folder) => {
                    let default_name = discover::real_name(&folder);
                    set_state.update(|rusterm| {
                        let Some(index) = rusterm
                            .workspaces
                            .iter()
                            .position(|ws| ws.key.number() == ws_key)
                        else {
                            rusterm.form = None;
                            return;
                        };
                        let Some((current_name, raw_name)) = rusterm.form.as_ref().and_then(|f| {
                            let cur = rusterm.workspaces.get(index)?.name.clone();
                            let raw = f
                                .name
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            Some((cur, raw))
                        }) else {
                            return;
                        };
                        let taken = unique_names::taken_workspaces(
                            rusterm,
                            rusterm.profile_index,
                            Some((rusterm.profile_index, index)),
                        );
                        let final_name = match raw_name {
                            Some(raw) => match unique_names::decide_workspace_given(
                                &taken,
                                &raw,
                                Some(&current_name),
                            ) {
                                Ok(ok) => ok,
                                Err(msg) => {
                                    if let Some(form) = &mut rusterm.form {
                                        form.name_error = Some(msg);
                                        form.checking = false;
                                    }
                                    return;
                                }
                            },
                            None => unique_names::decide_workspace_auto(&taken, &default_name),
                        };
                        if rusterm.form.take().is_some() {
                            rusterm.update_workspace(index, Some(folder), Some(&final_name));
                        }
                    });
                }
                Err(reason) => {
                    set_state.update(|rusterm| {
                        if let Some(form) = &mut rusterm.form {
                            form.error = Some(reason);
                            form.checking = false;
                        }
                    });
                }
            }
        }
    }
}

/// Takes an answer about the folder. One about a text that is no longer
/// there is dropped.
fn take_answer((state, set_state): Shared, sessions: &Rc<Sessions>, answer: Answer) {
    let fits = |text: &str| {
        state.with(|rusterm| {
            rusterm
                .form
                .as_ref()
                .is_some_and(|form| form.folder == text)
        })
    };
    match answer {
        Answer::Listed { text, rows, start } => {
            if fits(&text) {
                set_state.update(|rusterm| {
                    if let Some(form) = &mut rusterm.form {
                        form.list_arrived(rows, start);
                    }
                });
            }
        }
        Answer::Checked { text, folder } => {
            let editing = state.with(|rusterm| {
                rusterm
                    .form
                    .as_ref()
                    .filter(|form| form.folder == text && form.checking)
                    .map(|form| form.editing)
            });
            let Some(editing) = editing else {
                return;
            };
            match folder {
                Ok((folder, start)) => match editing {
                    None => create_workspace((state, set_state), sessions, &folder, &start),
                    Some(ws_key) => save_workspace_settings(
                        (state, set_state),
                        sessions,
                        ws_key,
                        &folder,
                        &start.name,
                    ),
                },
                Err(reason) => set_state.update(|rusterm| {
                    if let Some(form) = &mut rusterm.form {
                        form.error = Some(reason);
                        form.checking = false;
                    }
                }),
            }
        }
        Answer::Checkout { folder, main } => set_state.update(|rusterm| {
            let Some(form) = &mut rusterm.form else {
                return;
            };
            let editing = form.editing.and_then(|key| {
                let profile = &rusterm.profiles[rusterm.profile_index];
                profile.workspaces.iter().find(|ws| ws.key.number() == key)
            });
            if editing.is_some_and(|ws| ws.folder.as_ref() == Some(&folder)) {
                form.checkout = Some(main);
            }
        }),
        Answer::ProfileIdle(number, idle) => {
            let ui = Some(Rc::clone(sessions));
            profile_view::idle_answered((state, set_state), &ui, number, idle);
        }
        Answer::Switched(number) => set_state.update(|rusterm| rusterm.wanted.answered(number)),
        Answer::Picked(path) => {
            if state.with(|rusterm| rusterm.form.is_some()) {
                let formatted = sessions.shown_folder(&path);
                let ui = Some(Rc::clone(sessions));
                browse_into_folder((state, set_state), &ui, formatted);
            }
        }
    }
}

/// Closes the dialog and shows a new workspace with one shell in `folder`.
/// `start` is what it gets where the user chose nothing.
fn create_workspace(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    folder: &Path,
    start: &new_workspace::Start,
) {
    let checked = state.with(|rusterm| {
        let form = rusterm.form.as_ref()?;
        let taken = unique_names::taken_workspaces(rusterm, rusterm.profile_index, None);
        let raw = form
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        Some(match raw {
            Some(raw) => unique_names::decide_workspace_given(&taken, raw, None),
            None => Ok(unique_names::decide_workspace_auto(&taken, &start.name)),
        })
    });
    let Some(checked) = checked else {
        return;
    };
    let ws_name = match checked {
        Ok(name) => name,
        Err(msg) => {
            set_state.update(|rusterm| {
                if let Some(form) = &mut rusterm.form {
                    form.name_error = Some(msg);
                    form.checking = false;
                }
            });
            return;
        }
    };
    let ui = Some(Rc::clone(sessions));
    let binding = state.with(|h| h.profile.binding());
    let session = new_session(&ui, Some(folder.to_path_buf()), Some(&ws_name), binding);
    show(set_state, &ui, |rusterm| {
        let Some(form) = rusterm.form.take() else {
            return;
        };
        let mut workspace = Workspace::new(&ws_name, vec![session]);
        workspace.folder = Some(folder.to_path_buf());
        workspace.worktree_layout = form.layout.unwrap_or(start.layout);
        rusterm.add_workspace(workspace);
        // So that the side bar shows it.
        rusterm.filter.clear();
    });
}

/// Updates an existing workspace's folder and name without disturbing running
/// tabs, closes the dialog, and returns keyboard focus to the terminal.
/// Looks up the workspace by its stable `workspace_key` so background sorting
/// or creation cannot redirect the save onto a different workspace; if the
/// workspace is gone, closes the dialog and saves nothing.
fn save_workspace_settings(
    (_, set_state): Shared,
    sessions: &Rc<Sessions>,
    workspace_key: u64,
    folder: &Path,
    default_name: &str,
) {
    let mut shown = None;
    let mut saved_ok = false;
    set_state.update(|rusterm| {
        let Some(index) = rusterm
            .workspaces
            .iter()
            .position(|ws| ws.key.number() == workspace_key)
        else {
            rusterm.form = None;
            return;
        };
        let Some((current_name, raw_name)) = rusterm.form.as_ref().and_then(|form| {
            let current = rusterm.workspaces.get(index)?.name.clone();
            let raw = form
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some((current, raw))
        }) else {
            return;
        };
        let taken = unique_names::taken_workspaces(
            rusterm,
            rusterm.profile_index,
            Some((rusterm.profile_index, index)),
        );
        let final_name = match raw_name {
            Some(raw) => {
                match unique_names::decide_workspace_given(&taken, &raw, Some(&current_name)) {
                    Ok(ok) => ok,
                    Err(msg) => {
                        if let Some(form) = &mut rusterm.form {
                            form.name_error = Some(msg);
                            form.checking = false;
                        }
                        return;
                    }
                }
            }
            None => unique_names::decide_workspace_auto(&taken, default_name),
        };
        let Some(form) = rusterm.form.take() else {
            return;
        };
        if let Some(ws) = rusterm.workspaces.get_mut(index) {
            ws.worktree_layout = form.layout();
        }
        rusterm.update_workspace(index, Some(folder.to_path_buf()), Some(&final_name));
        shown = rusterm.shown_live();
        saved_ok = true;
    });
    if saved_ok {
        sessions.focus(shown);
    }
}

/// A new tab: a shell in `folder`, or a sample one when nothing runs. With
/// `rustermd` the shell is started when the tab is shown, off this thread.
fn new_session(
    ui: &Ui,
    folder: Option<PathBuf>,
    workspace_name: Option<&str>,
    binding: Binding,
) -> Session {
    if let Some(sessions) = ui {
        if sessions.has_daemon() {
            return sessions.unstarted(folder.as_deref(), &binding);
        }
        sessions.start_in(
            &tab_id::new(),
            folder.as_deref(),
            workspace_name,
            true,
            &binding,
        )
    } else {
        let mut tab = Session::new("~", None, Program::Shell, Status::Idle);
        tab.auth_source = binding.auth_source;
        tab.path = folder;
        tab
    }
}

fn open_tab(shared: Shared, ui: &Ui) -> Action {
    open_tab_as(shared, ui, None)
}
fn open_tab_as((state, set_state): Shared, ui: &Ui, source: Option<AuthSource>) -> Action {
    let ui = ui.clone();
    action(move || {
        let (folder, ws_name) = state.with(|h| (h.folder(), h.current().map(|w| w.name.clone())));
        if ws_name.is_none() {
            return;
        }
        let mut binding = state.with(|h| h.profile.binding());
        if let Some(method) = source {
            binding.auth_source = method
        }
        if !binding.valid() {
            return;
        }
        let session = new_session(&ui, folder, ws_name.as_deref(), binding);
        show(set_state, &ui, |rusterm| rusterm.open_session(session));
    })
}

/// Captures the latest live folder, branch, status, and Claude Code session
/// metadata onto `session` right before soft-closing or right after revival.
/// The tab is in no workspace then.
fn snapshot_live_session(h: &mut Rusterm, session: &mut Session, sessions: &Sessions) {
    let Some(id) = session.live else {
        return;
    };
    let Some(live) = sessions.live(id) else {
        return;
    };
    let live_path = live.folder();
    session.folder = sessions.shown_folder(&live_path);
    session.path = Some(live_path);
    session.branch = live.branch();
    let live_exit = live.exit();
    let report = live.status();
    let claude = live.claude_session();
    let keep = sessions.daemon_unreachable() || h.quit_confirmed || sessions.claude_unknown(id);
    let next = h.shown_update(session, live_exit, report.as_ref(), claude.as_ref());
    h.see(session, live_exit, report.as_ref(), claude.as_ref(), keep);
    next.show_in(session, Instant::now());
}

/// Closes the tab at `index`, or the selected one. Pinned tabs are protected
/// and ignored. Running sessions are soft-closed (parked) during `undo_grace`
/// for instant `⌘⇧T` revival. A workspace that runs shells does not stay
/// without one.
fn close_tab((state, set_state): Shared, ui: &Ui, index: Option<usize>) -> Action {
    let ui = ui.clone();
    action(move || {
        if let Some(sessions) = &ui {
            let target = state.with(|h| {
                let ws = h.current()?;
                ws.sessions.get(index.unwrap_or(ws.selected))?.live
            });
            if let Some(id) = target.filter(|&id| sessions.is_tty(id)) {
                tty::finish((state, set_state), sessions, id, None);
                return;
            }
            sessions.reap_expired_parked(Instant::now());
        }
        let mut closed_ctx = None;
        let mut empty = false;
        set_state.update(|rusterm| {
            rusterm.tab_menu = None;
            let Some(workspace) = rusterm.current() else {
                return;
            };
            let tab_index = index.unwrap_or(workspace.selected);
            let ws_name = workspace.name.clone();
            let ws_folder = workspace.folder.clone();
            if let Some(session) = rusterm.close_session(tab_index) {
                closed_ctx = Some((ws_name, ws_folder, tab_index, session));
            }
            empty = rusterm.current().is_some_and(|w| w.sessions.is_empty());
        });
        let Some((ws_name, ws_folder, tab_index, mut closed)) = closed_ctx else {
            return;
        };
        // A shell that is on its way is not for the closed tab any more.
        closed.starting = None;
        if let Some(sessions) = &ui {
            if let Some(id) = closed.live {
                ask::window::on_tab_closed((state, set_state), sessions, id);
            }
            sessions.drop_kept(&closed.tab_id, None);
            set_state.update(|h| snapshot_live_session(h, &mut closed, sessions));
            if let Some(id) = closed.live {
                tty::cancel_children((state, set_state), sessions, id);
                // Its number stays, also when the terminal ends now: the next
                // window looks for it when that message was lost.
                if closed.exit.is_some() {
                    sessions.hard_close(id);
                } else {
                    sessions.park(id);
                }
            }
        }
        let mut evicted = None;
        set_state.update(|rusterm| {
            evicted = rusterm.push_closed_tab(ClosedTab {
                workspace_name: ws_name,
                workspace_folder: ws_folder,
                tab_index,
                session: closed,
                closed_at: Instant::now(),
            });
        });
        if let (Some(sessions), Some(evicted_id)) = (&ui, evicted) {
            sessions.hard_close(evicted_id);
        }
        let next = (empty && ui.is_some()).then(|| {
            let (folder, ws_name) =
                state.with(|h| (h.folder(), h.current().map(|w| w.name.clone())));
            new_session(
                &ui,
                folder,
                ws_name.as_deref(),
                state.with(|h| h.profile.binding()),
            )
        });
        show(set_state, &ui, |rusterm| {
            if let Some(session) = next {
                rusterm.open_session(session);
            }
        });
    })
}

/// Outcome of reopening the most recently closed tab.
#[derive(Clone, Debug)]
pub(crate) struct ReopenedTab {
    pub(crate) session_id: Option<SessionId>,
    pub(crate) workspace: String,
    pub(crate) workspace_index: usize,
    pub(crate) index: usize,
    pub(crate) revived_live: bool,
    pub(crate) resumed_claude: bool,
    /// The conversation is being asked about; it is typed after that.
    pub(crate) checking: bool,
}

fn resolve_closed_tab_workspace(rusterm: &Rusterm, entry: &ClosedTab) -> usize {
    if let Some(folder) = entry.workspace_folder.as_deref() {
        if let Some(pos) = rusterm
            .workspaces
            .iter()
            .position(|w| w.folder.as_deref() == Some(folder) && w.name == entry.workspace_name)
        {
            return pos;
        }
        if let Some(pos) = rusterm
            .workspaces
            .iter()
            .position(|w| w.folder.as_deref() == Some(folder))
        {
            return pos;
        }
    }
    if let Some(pos) = rusterm
        .workspaces
        .iter()
        .position(|w| w.name == entry.workspace_name)
    {
        return pos;
    }
    rusterm
        .selected
        .min(rusterm.workspaces.len().saturating_sub(1))
}

/// Reopens the most recently closed tab across workspaces (LIFO):
/// - Tier 1: revives a parked live PTY instantaneously if still within grace.
/// - Tier 2: opens a fresh tab at the original folder and runs
///   `claude --resume <id>` when a valid Claude session ID was recorded.
fn reopen_closed_tab_now(shared: Shared, ui: &Ui) -> Result<ReopenedTab, String> {
    let closed = take_closed_tab(shared, ui)?;
    let started = match ui {
        Some(sessions) if !closed.revived => {
            let (id, folder, binding, name) = closed.to_start(shared.0);
            Some(if sessions.has_daemon() {
                let mut tab = sessions.unstarted(folder.as_deref(), &binding);
                tab.tab_id = id;
                tab
            } else {
                sessions.start_in(&id, folder.as_deref(), Some(&name), true, &binding)
            })
        }
        _ => None,
    };
    Ok(restore_closed_tab(shared, ui, closed, started, true))
}

/// A closed tab whose new shell is on its way. It is in no workspace yet, and
/// the saved file has it, so a window that ends meanwhile does not lose it.
#[derive(Clone, Debug)]
struct Reopened {
    /// The key of the workspace that it goes to.
    workspace: u64,
    at: usize,
    session: Session,
}

/// A closed tab that is on its way back.
pub(crate) struct Reopening {
    entry: ClosedTab,
    /// Its place in the list of closed tabs.
    at: usize,
    /// The workspace that it goes to.
    pub(crate) workspace: usize,
    /// Its shell still ran, so it needs no new one.
    pub(crate) revived: bool,
}

impl Reopening {
    /// The id, the folder, the sign-in and the workspace of the new shell.
    pub(crate) fn to_start(
        &self,
        state: ReadSignal<Rusterm>,
    ) -> (String, Option<PathBuf>, Binding, String) {
        let (name, of_workspace, mut binding) = state.with(|h| {
            let ws = &h.workspaces[self.workspace];
            (ws.name.clone(), ws.folder.clone(), h.profile.binding())
        });
        let session = &self.entry.session;
        binding.auth_source = session.auth_source;
        let folder = session.path.clone().or(of_workspace);
        (session.tab_id.clone(), folder, binding, name)
    }
}

/// Takes the tab that was closed last from the list, and its shell back when
/// that still runs.
pub(crate) fn take_closed_tab((state, set_state): Shared, ui: &Ui) -> Result<Reopening, String> {
    if let Some(sessions) = ui {
        sessions.reap_expired_parked(Instant::now());
    }
    let mut popped = None;
    set_state.update(|rusterm| {
        if rusterm.closed_tabs.is_empty() || rusterm.workspaces.is_empty() {
            return;
        }
        rusterm.tab_list = false;
        rusterm.tab_menu = None;
        rusterm.workspace_menu = None;
        rusterm.workspace_sort_menu = false;
        rusterm.picker = None;
        rusterm.quick_tab_picker = None;
        popped = rusterm.closed_tabs.pop();
    });
    let Some(entry) = popped else {
        return Err("no closed tabs to reopen".to_owned());
    };
    let at = state.with(|h| h.closed_tabs.len());
    let workspace = state.with(|rusterm| resolve_closed_tab_workspace(rusterm, &entry));
    let revived = match (ui, entry.session.live) {
        (Some(sessions), Some(id)) => sessions.revive(id),
        _ => false,
    };
    Ok(Reopening {
        entry,
        at,
        workspace,
        revived,
    })
}

impl Rusterm {
    pub(crate) fn begin_reopening(&mut self, closed: &Reopening) {
        let mut session = closed.entry.session.clone();
        self.decide_now(&mut session);
        let Some(workspace) = self.workspaces.get(closed.workspace) else {
            return;
        };
        session.live = None;
        // No Claude is in the new shell yet.
        session.resume_pending = session.claude_session_id.is_some();
        self.reopening.push(Reopened {
            workspace: workspace.key.number(),
            at: closed.entry.tab_index,
            session,
        });
    }

    /// Whether the tab with this id has a conversation and is being reopened.
    pub(crate) fn reopens_a_conversation(&self, tab_id: &str) -> bool {
        let mut all = self.reopening.iter().map(|back| &back.session);
        all.any(|tab| tab.tab_id == tab_id && tab.has_conversation())
    }

    /// The tab that `params` name by its id, when it is being reopened.
    fn reopening_target(&self, params: &serde_json::Value) -> Option<Target> {
        let named = params.get("session_id").or_else(|| params.get("target"));
        let id = tab_id::normalized(named?.as_str()?.trim())?;
        let back = self.reopening.iter().find(|b| b.session.tab_id == id)?;
        let ws = self
            .workspaces
            .iter()
            .find(|ws| ws.key.number() == back.workspace)?;
        Some(Target::of(ws, &back.session))
    }

    pub(crate) fn end_reopening(&mut self, tab_id: &str) {
        self.reopening.retain(|tab| tab.session.tab_id != tab_id);
    }
}

/// Puts a tab that could not be opened back in its place.
pub(crate) fn keep_closed_tab(set_state: WriteSignal<Rusterm>, closed: Reopening) {
    let Reopening { mut entry, at, .. } = closed;
    entry.session.live = None;
    set_state.update(|rusterm| {
        rusterm.end_reopening(&entry.session.tab_id);
        rusterm.ask_afresh(&mut entry.session);
        let at = at.min(rusterm.closed_tabs.len());
        rusterm.closed_tabs.insert(at, entry);
    });
}

/// Adds the closed tab to its workspace, with the shell in `started` when it
/// has a new one. With `focus` it is shown.
pub(crate) fn restore_closed_tab(
    (state, set_state): Shared,
    ui: &Ui,
    closed: Reopening,
    started: Option<Session>,
    focus: bool,
) -> ReopenedTab {
    let Reopening {
        mut entry,
        workspace: ws_idx,
        revived: revived_live,
        ..
    } = closed;
    let ws_name = state.with(|h| h.workspaces[ws_idx].name.clone());
    let mut checking = false;
    let mut taken = false;
    let mut pending = Vec::new();
    let mut restored_session = if revived_live {
        if let Some(sessions) = ui {
            set_state.update(|h| snapshot_live_session(h, &mut entry.session, sessions));
        }
        entry.session.pinned = false;
        entry.session.starting = None;
        entry.session
    } else {
        // What was seen is of the old shell, and the new one has to know which
        // conversation it resumes.
        if !entry.session.changes.is_empty() {
            set_state.update(|h| h.decide_now(&mut entry.session));
        }
        let mut binding = state.with(|h| h.profile.binding());
        binding.auth_source = entry.session.auth_source;
        // What the new tab holds: the closed one, without what an open tab has.
        let mut kept = entry.session.clone();
        // What it waits for, it can go on waiting for beside a tab that shows
        // it. Its own it gives up only to one that surely has it (#125).
        if let Some(id) = kept.claude_session_id.clone() {
            if state.with(|h| h.shows_in_a_tab(&id)) {
                taken = true;
                let other = kept.waiting_claude_session_id.take();
                let other = other.filter(|other| *other != id);
                if state.with(|h| h.holds_for_good(Some(&id), &[])) {
                    eprintln!("{CLI}: not resuming {id}: an open tab has that conversation");
                    kept.claude_session_id = None;
                    kept.waiting_claude_session_id = other;
                } else {
                    resume_once::wait_for_its_own(&mut kept, other);
                }
            }
        }
        kept.tidy_waiting();
        let saved_name = entry
            .session
            .session_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let (Some(sessions), Some(mut s)) = (ui, started) {
            s.session_name = saved_name;
            s.named_here = entry.session.named_here;
            s.claude_name.clone_from(&entry.session.claude_name);
            s.read_only = entry.session.read_only;
            s.read_only_launch = entry.session.read_only_launch;
            s.read_only_agent = entry.session.read_only_agent;
            s.read_only_saw_agent = entry.session.read_only_saw_agent;
            s.read_only_sessions
                .clone_from(&entry.session.read_only_sessions);
            s.features = entry.session.features;
            s.claude_session_id = kept.claude_session_id;
            s.waiting_claude_session_id = kept.waiting_claude_session_id;
            s.further_waiting_session_ids = kept.further_waiting_session_ids;
            s.resume_pending = kept.resume_pending;
            s.other_agent = kept.other_agent.map(|agent| other_agent::AgentSession {
                waits: true,
                asked: false,
                ..agent
            });
            s.own_waits = kept.own_waits;
            s.efforts = kept.efforts;
            let held_id = [&s.claude_session_id, &s.waiting_claude_session_id]
                .iter()
                .any(|id| id.is_some());
            if held_id || s.waiting_agy().is_some() {
                // Kept while it is asked about, off this thread.
                if held_id {
                    s.program = Program::Claude;
                    s.resume_pending = true;
                    s.restored_status_pending = true;
                }
                if let Some((id, live)) = s
                    .live
                    .and_then(|id| sessions.live(id).map(|live| (id, live)))
                {
                    let held = state.with(|h| {
                        h.profiles
                            .iter()
                            .flat_map(|p| &p.workspaces)
                            .flat_map(|w| &w.sessions)
                            .filter_map(resume_look::own_by_now)
                            .collect()
                    });
                    checking = true;
                    pending.push(resume_once::Pending {
                        tab_id: s.tab_id.clone(),
                        live: id,
                        binding: binding.clone(),
                        places: resume_guard::Places::current(),
                        input_seq: live.transport().user_input_seq(),
                        user_keys: live.transport().user_keys(),
                        seen: s.claude_session_id.clone(),
                        look: resume_once::Look::First {
                            tab: Box::new(s.clone()),
                            held,
                            gone: None,
                            left: None,
                        },
                    });
                }
            }
            s
        } else {
            let mut s = entry.session;
            s.live = None;
            s.exit = None;
            s.pinned = false;
            s
        }
    };

    let session_id = restored_session.live;
    let awaited = checking.then(|| restored_session.tab_id.clone());
    let tab_index = entry.tab_index;
    let mut final_ws_idx = ws_idx;
    let mut final_ws_name = ws_name;
    let mut final_tab_idx = 0;

    let add = |rusterm: &mut Rusterm| {
        rusterm.watch_for_writers(std::mem::take(&mut pending));
        let seq = rusterm.next_activity_seq();
        restored_session.last_active_seq = seq;
        if focus {
            rusterm.selected = ws_idx;
        }
        let ws = &mut rusterm.workspaces[ws_idx];
        let key = ws.key.number();
        let insert_at = tab_index.clamp(ws.pinned_count(), ws.sessions.len());
        let shown = ws.selected;
        ws.sessions.insert(insert_at, restored_session.clone());
        ws.last_active_seq = seq;
        final_tab_idx = if focus {
            ws.selected = insert_at;
            ws.apply_tab_sort();
            ws.selected
        } else {
            ws.selected = shown + usize::from(insert_at <= shown);
            ws.apply_tab_sort_tracking(Some(insert_at))
                .unwrap_or(insert_at)
        };
        // From here the tab is in its workspace, and no longer only on its way.
        rusterm.end_reopening(&restored_session.tab_id);
        if let Some(tab_id) = &awaited {
            rusterm.await_claude(tab_id);
        } else if let Some(live) = session_id.filter(|_| taken) {
            rusterm.refuse_texts(&restored_session.tab_id, live, held_text::TAKEN, 0);
        }
        rusterm.apply_workspace_sort();
        final_ws_idx = rusterm.workspace_of(key).unwrap_or(ws_idx);
        final_ws_name = rusterm.workspaces[final_ws_idx].name.clone();
    };
    if focus {
        show(set_state, ui, add);
        if let Some(sessions) = ui {
            sessions.show(session_id);
            sessions.focus(session_id);
        }
    } else {
        set_state.update(add);
        if let Some(sessions) = ui {
            sessions.show(state.with(Rusterm::shown_live));
        }
    }
    // A closed tab hears no wake: what the scan read meanwhile is taken here.
    let back = ui.as_ref().zip(session_id.filter(|_| revived_live));
    if let Some((live, id)) = back.and_then(|(sessions, id)| Some((sessions.live(id)?, id))) {
        take_agy((state, set_state), &live, id);
    }

    ReopenedTab {
        session_id,
        workspace: final_ws_name,
        workspace_index: final_ws_idx,
        index: final_tab_idx,
        revived_live,
        // Never typed by the time this returns.
        resumed_claude: false,
        checking,
    }
}

/// UI action for `⌘⇧T` and `#reopen-closed-tab`.
pub(crate) fn reopen_closed_tab(shared: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let _ = reopen_closed_tab_now(shared, &ui);
    })
}

/// Opens the right-click context menu for the tab at `index`.
fn open_tab_menu(set_state: WriteSignal<Rusterm>, index: usize, position: (f32, f32)) -> Action {
    action(move || {
        set_state.update(|rusterm| {
            rusterm.tab_list = false;
            rusterm.workspace_menu = None;
            rusterm.workspace_sort_menu = false;
            rusterm.picker = None;
            rusterm.tab_menu = Some(TabContextMenu { index, position });
        });
    })
}

/// Opens the App Settings dialog (`⌘,` / sidebar `Settings`).
pub(crate) fn open_app_settings((_, set_state): Shared, _ui: &Ui) -> Action {
    action(move || {
        set_state.update(|rusterm| {
            rusterm.tab_list = false;
            rusterm.tab_menu = None;
            rusterm.workspace_menu = None;
            rusterm.workspace_sort_menu = false;
            rusterm.picker = None;
            rusterm.shut_tab_settings();
            rusterm.hive = None;
            rusterm.judge_settings = false;
            if !rusterm.app_settings_open {
                rusterm.app_settings_open = true;
                if let Some(results) = rusterm.rush_results.clone() {
                    rusterm.rush_query += 1;
                    let query = rusterm.rush_query;
                    rusterm.rush_version = std::thread::Builder::new()
                        .name("rush version".into())
                        .spawn(move || {
                            results.send((query, build_info::rush()));
                        })
                        .map_or_else(|_| Default::default(), |_| build_info::Rush::Asking);
                }
            }
        });
    })
}

/// Closes the App Settings dialog and returns focus to the terminal.
pub(crate) fn close_app_settings((state, set_state): Shared, ui: &Ui) {
    set_state.update(|rusterm| {
        rusterm.app_settings_open = false;
        rusterm.judge_settings = false;
    });
    if let Some(sessions) = ui {
        sessions.focus(state.with(Rusterm::shown_live));
    }
}

/// The switch for the Rusterm skills and startup text, for tabs opened from now
/// on.
pub(crate) fn set_plain_terminal((_, set_state): Shared, ui: &Ui, plain: bool) {
    set_state.update(|rusterm| rusterm.plain_terminal = plain);
    if let Some(sessions) = ui {
        sessions.set_plain_terminal(plain);
    }
}

/// Updates the Global (App-level) Auto-Ask default (`On` / `Off`) and syncs to `rustermd`.
pub(crate) fn set_global_auto_nudge((_, set_state): Shared, _ui: &Ui, enabled: bool) {
    set_state.update(|rusterm| {
        rusterm.features.auto_nudge = enabled;
    });
}

/// Updates a Workspace's Auto-Ask override (`Inherit` / `On` / `Off`) and syncs to `rustermd`.
pub(crate) fn set_workspace_auto_nudge(
    (_, set_state): Shared,
    _ui: &Ui,
    ws_idx: usize,
    flag: FeatureFlag,
) {
    set_state.update(|rusterm| {
        if let Some(ws) = rusterm.workspaces.get_mut(ws_idx) {
            ws.features.auto_nudge = flag;
        }
    });
}

/// Opens the Tab Settings dialog for the active tab.
pub(crate) fn open_tab_settings(state: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        state.1.update(|rusterm| {
            rusterm.tab_list = false;
            rusterm.tab_menu = None;
            rusterm.workspace_menu = None;
            rusterm.workspace_sort_menu = false;
            rusterm.picker = None;
            rusterm.app_settings_open = false;
            rusterm.tab_settings_open = true;
            let shown = rusterm.current().and_then(|w| w.current());
            rusterm.tab_settings_for = shown.map(|tab| tab.tab_id().to_owned());
        });
        name_edit::begin(state, &ui, true);
    })
}

/// Closes the Tab Settings dialog and returns focus to the terminal.
pub(crate) fn close_tab_settings((state, set_state): Shared, ui: &Ui) {
    set_state.update(Rusterm::shut_tab_settings);
    if let Some(sessions) = ui {
        sessions.focus(state.with(Rusterm::shown_live));
    }
}

/// Updates a Tab's Auto-Ask override (`Inherit` / `On` / `Off`) and syncs to `rustermd`.
pub(crate) fn set_tab_auto_nudge(
    (_, set_state): Shared,
    _ui: &Ui,
    ws_idx: usize,
    tab_idx: usize,
    flag: FeatureFlag,
) {
    set_state.update(|rusterm| {
        if let Some(session) = rusterm
            .workspaces
            .get_mut(ws_idx)
            .and_then(|ws| ws.sessions.get_mut(tab_idx))
            .filter(|session| session.tty_parent.is_none())
        {
            session.features.auto_nudge = flag;
        }
    });
}

/// Dismisses the active tab's inline auto-nudge notice strip (#36).
pub(crate) fn dismiss_auto_nudge_notice((_, set_state): Shared) -> Action {
    action(move || {
        set_state.update(|rusterm| {
            if let Some(session) = rusterm.current_mut().and_then(Workspace::current_mut) {
                session.auto_nudge_notice = None;
            }
        });
    })
}

/// Closes the tab context menu without acting and returns keyboard focus to
/// the terminal.
fn close_tab_menu((state, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        set_state.update(|rusterm| rusterm.tab_menu = None);
        if let Some(sessions) = &ui {
            sessions.focus(state.with(Rusterm::shown_live));
        }
    })
}

/// Toggles the pinned state of the tab at `index`, closes the context menu,
/// and returns focus to the terminal.
fn toggle_pin_tab((_, set_state): Shared, ui: &Ui, index: usize) -> Action {
    let ui = ui.clone();
    action(move || {
        show(set_state, &ui, |rusterm| {
            rusterm.tab_menu = None;
            rusterm.toggle_session_pinned(index);
        });
    })
}

/// Moves the tab at `index` in the current workspace by `delta` within its pin zone.
fn move_tab_at((_, set_state): Shared, ui: &Ui, index: usize, delta: isize) -> Action {
    let ui = ui.clone();
    action(move || {
        show(set_state, &ui, |rusterm| {
            rusterm.tab_menu = None;
            let ws_idx = rusterm.selected;
            rusterm.move_session(ws_idx, index, delta);
        });
    })
}

/// Moves the currently selected tab left (`-1`) or right (`+1`) within its pin zone.
pub(crate) fn move_selected_tab((_, set_state): Shared, ui: &Ui, delta: isize) -> Action {
    let ui = ui.clone();
    action(move || {
        show(set_state, &ui, |rusterm| {
            let ws_idx = rusterm.selected;
            if let Some(ws) = rusterm.workspaces.get(ws_idx) {
                let tab_idx = ws.selected;
                rusterm.move_session(ws_idx, tab_idx, delta);
            }
        });
    })
}

/// Sets the tab sort order for the currently selected workspace.
fn set_current_tab_sort((_, set_state): Shared, order: SortOrder) -> Action {
    action(move || {
        set_state.update(|rusterm| {
            let ws_idx = rusterm.selected;
            rusterm.set_tab_sort(ws_idx, order);
        });
    })
}

/// Opens the right-click context menu for the workspace at `index`.
fn open_workspace_menu(
    set_state: WriteSignal<Rusterm>,
    index: usize,
    position: (f32, f32),
) -> Action {
    action(move || {
        set_state.update(|rusterm| {
            rusterm.tab_list = false;
            rusterm.tab_menu = None;
            rusterm.workspace_sort_menu = false;
            rusterm.picker = None;
            rusterm.workspace_menu = Some(WorkspaceContextMenu { index, position });
        });
    })
}

/// Closes the workspace context menu without acting and returns focus to the terminal.
fn close_workspace_menu((state, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        set_state.update(|rusterm| rusterm.workspace_menu = None);
        if let Some(sessions) = &ui {
            sessions.focus(state.with(Rusterm::shown_live));
        }
    })
}

/// Toggles the pinned state of the workspace at `index` and closes the context menu.
fn toggle_pin_workspace((_, set_state): Shared, ui: &Ui, index: usize) -> Action {
    let ui = ui.clone();
    action(move || {
        show(set_state, &ui, |rusterm| {
            rusterm.workspace_menu = None;
            rusterm.toggle_workspace_pinned(index);
        });
    })
}

/// Moves the workspace at `index` by `delta` within its pin zone and closes the context menu.
fn move_workspace_at((_, set_state): Shared, ui: &Ui, index: usize, delta: isize) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        set_state.update(|rusterm| {
            rusterm.workspace_menu = None;
            rusterm.move_workspace(index, delta);
            shown = rusterm.shown_live();
        });
        if let Some(sessions) = &ui {
            sessions.focus(shown);
        }
    })
}

/// Toggles the sidebar workspace sort popover menu.
fn toggle_workspace_sort_menu((_, set_state): Shared) -> Action {
    action(move || {
        set_state.update(|rusterm| {
            rusterm.tab_list = false;
            rusterm.tab_menu = None;
            rusterm.workspace_menu = None;
            rusterm.picker = None;
            rusterm.workspace_sort_menu = !rusterm.workspace_sort_menu;
        });
    })
}

/// Closes the workspace sort popover menu and returns focus to the terminal.
fn close_workspace_sort_menu((state, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        set_state.update(|rusterm| rusterm.workspace_sort_menu = false);
        if let Some(sessions) = &ui {
            sessions.focus(state.with(Rusterm::shown_live));
        }
    })
}

/// Sets the workspace sort order, closes the sort menu, and returns focus to the terminal.
fn set_workspace_sort_action((_, set_state): Shared, ui: &Ui, order: SortOrder) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        set_state.update(|rusterm| {
            rusterm.workspace_sort_menu = false;
            rusterm.set_workspace_sort(order);
            shown = rusterm.shown_live();
        });
        if let Some(sessions) = &ui {
            sessions.focus(shown);
        }
    })
}

/// Closes the list of all tabs without a choice: the strip stays where it is,
/// and the keyboard goes back to the terminal.
fn close_tab_list((state, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        set_state.update(|rusterm| rusterm.tab_list = false);
        if let Some(sessions) = &ui {
            sessions.focus(state.with(Rusterm::shown_live));
        }
    })
}

/// Toggles the "Go to tab" (`⌘P`) modal.
fn toggle_picker((state, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let is_open = state.with(|rusterm| rusterm.picker.is_some());
        if is_open {
            close_picker((state, set_state), &ui);
        } else {
            set_state.update(|rusterm| {
                rusterm.tab_list = false;
                rusterm.tab_menu = None;
                rusterm.workspace_menu = None;
                rusterm.workspace_sort_menu = false;
                rusterm.picker = Some(picker::Picker::default());
            });
        }
    })
}

/// Closes the "Go to tab" modal and returns keyboard focus to the terminal.
pub(crate) fn close_picker((_, set_state): Shared, ui: &Ui) {
    let mut shown = None;
    set_state.update(|rusterm| {
        rusterm.picker = None;
        shown = rusterm.shown_live();
    });
    if let Some(sessions) = ui {
        sessions.focus(shown);
    }
}

/// Moves the chosen row in the "Go to tab" modal and scrolls it into view.
pub(crate) fn step_picker((_, set_state): Shared, ui: &Ui, forward: bool) {
    let mut target = None;
    set_state.update(|rusterm| {
        let count = rusterm
            .picker
            .as_ref()
            .map_or(0, |p| p.matches(&rusterm.workspaces).len());
        if let Some(picker) = &mut rusterm.picker {
            picker.step(count, forward);
            target = picker.selected_index(count);
        }
    });
    if let (Some(sessions), Some(index)) = (ui, target) {
        sessions.scroll_to_child_top("go-to-tab-list", &format!("go-to-tab-row-{index}"));
    }
}

/// Confirms the chosen row in the "Go to tab" modal.
pub(crate) fn confirm_picker((state, set_state): Shared, ui: &Ui) {
    let selected = state.with(|rusterm| {
        let picker = rusterm.picker.as_ref()?;
        let matches = picker.matches(&rusterm.workspaces);
        let index = picker.selected_index(matches.len())?;
        let m = &matches[index];
        Some((m.workspace_index, m.session_index))
    });
    if let Some((workspace_index, session_index)) = selected {
        select_picker_match((state, set_state), ui, workspace_index, session_index);
    }
}

/// Closes the "Go to tab" modal and switches to the chosen workspace and tab.
pub(crate) fn select_picker_match(
    (_, set_state): Shared,
    ui: &Ui,
    workspace_index: usize,
    session_index: usize,
) {
    show(set_state, ui, |rusterm| {
        rusterm.picker = None;
        rusterm.select_workspace(workspace_index);
        rusterm.select_session(session_index);
    });
}

/// Replaces the program of the session `id` with a new shell, in its tab.
fn start_again((state, set_state): Shared, ui: &Ui, id: SessionId) -> Action {
    let ui = ui.clone();
    action(move || {
        let Some(sessions) = &ui else {
            return;
        };
        let failed = matches!(sessions.tab(id), Some(Tab::Failed(_)));
        let saved = |h: &Rusterm| {
            let tab = h.workspaces.iter().flat_map(|w| &w.sessions);
            let mut of = tab.filter(|tab| tab.live == Some(id));
            of.next().is_some_and(Session::has_conversation)
        };
        // Nothing ran in it, so it starts as when it is first shown.
        if failed && state.with(saved) {
            sessions.close(id);
            show(set_state, &ui, |rusterm| {
                if let Some(session) = rusterm.live_session(id) {
                    session.live = None;
                }
            });
            return;
        }
        // A shell that did not start is tried again where it was to start.
        let (folder, ws_name) = match sessions.tab(id) {
            Some(Tab::Failed(_)) => {
                state.with(|rusterm| (rusterm.path_of(id), rusterm.workspace_name_of(id)))
            }
            _ => state.with(|rusterm| (rusterm.folder_of(id), rusterm.workspace_name_of(id))),
        };
        let tab = state.with(|rusterm| rusterm.tab_id_of(id));
        sessions.close(id);
        let binding = state.with(|h| {
            let mut b = h.profile.binding();
            if let Some((w, t)) = find_session_location(h, id) {
                b.auth_source = h.workspaces[w].sessions[t].auth_source;
            }
            b
        });
        let tab = tab.unwrap_or_else(tab_id::new);
        let next = if sessions.has_daemon() {
            let mut next = sessions.unstarted(folder.as_deref(), &binding);
            next.tab_id = tab;
            next
        } else {
            sessions.start_in(&tab, folder.as_deref(), ws_name.as_deref(), true, &binding)
        };
        show(set_state, &ui, |rusterm| {
            if let Some(session) = rusterm.live_session(id) {
                let pinned = session.pinned;
                let features = session.features;
                let agent = session.other_agent.take();
                *session = next;
                session.pinned = pinned;
                session.features = features;
                session.other_agent = agent.map(|agent| other_agent::AgentSession {
                    waits: true,
                    asked: false,
                    ..agent
                });
            }
        });
    })
}

/// Opens or closes the Tab Inspector. In a narrow window it toggles the
/// temporary right-side overlay without resizing the terminal.
fn set_inspector((_, set_state): Shared, ui: &Ui, open: Option<bool>) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        set_state.update(|rusterm| {
            if rusterm.inspector_fits() {
                rusterm.inspector_open = open.unwrap_or(!rusterm.inspector_open);
                if !rusterm.inspector_open {
                    rusterm.cancel_section_drag();
                }
            } else {
                rusterm.inspector_overlay_open = open.unwrap_or(!rusterm.inspector_overlay_open);
                if !rusterm.inspector_overlay_open {
                    rusterm.cancel_section_drag();
                }
            }
            shown = rusterm.shown_live();
        });
        if let Some(sessions) = &ui {
            sessions.focus(shown);
        }
    })
}

pub(crate) fn toggle_inspector(shared: Shared, ui: &Ui) -> Action {
    set_inspector(shared, ui, None)
}

pub(crate) fn close_inspector(shared: Shared, ui: &Ui) -> Action {
    set_inspector(shared, ui, Some(false))
}

/// Toggles the Telemetry & Concurrency Gate Control panel.
fn toggle_telemetry((state, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut open = false;
        let mut shown = None;
        set_state.update(|rusterm| {
            rusterm.telemetry_open = !rusterm.telemetry_open;
            rusterm.telemetry_scroll = 0;
            open = rusterm.telemetry_open;
            shown = rusterm.shown_live();
        });
        if let Some(sessions) = &ui {
            sessions.set_telemetry_open(open);
            if !open {
                sessions.focus(shown);
            }
        }
        let _ = state;
    })
}

/// Closes the Telemetry panel and returns keyboard focus to the terminal.
pub(crate) fn close_telemetry((_, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        set_state.update(|rusterm| {
            rusterm.telemetry_open = false;
            shown = rusterm.shown_live();
        });
        if let Some(sessions) = &ui {
            sessions.set_telemetry_open(false);
            sessions.focus(shown);
        }
    })
}

/// Adjusts the Heavy Build Gate concurrency limit by `delta` (`-1` or `+1`).
fn adjust_gate((_, set_state): Shared, ui: &Ui, delta: i32) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut next_limit = None;
        set_state.update(|rusterm| {
            let snap = rusterm.telemetry.get_or_insert_with(Default::default);
            let current = snap.gate_limit.max(1) as i32;
            let updated = (current + delta).clamp(1, 64) as usize;
            snap.gate_limit = updated;
            next_limit = Some(updated);
        });
        if let (Some(sessions), Some(limit)) = (&ui, next_limit) {
            let number = sessions.set_gate(limit);
            set_state.update(|h| h.wanted.add(number, Switch::Gate(limit)));
        }
    })
}

/// Toggles per-session debug trace in `rush --daemon` (or sample state).
fn toggle_debug_trace((_, set_state): Shared, ui: &Ui, session_id: String) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut next_enabled = false;
        set_state.update(|rusterm| {
            let snap = rusterm.telemetry.get_or_insert_with(Default::default);
            next_enabled = !snap.debug_trace_for(&session_id);
            Switch::Debug(session_id.clone(), next_enabled).put_into(snap);
        });
        if let Some(sessions) = &ui {
            let number = sessions.set_debug(&session_id, next_enabled);
            let switch = Switch::Debug(session_id.clone(), next_enabled);
            set_state.update(|h| h.wanted.add(number, switch));
        }
    })
}

/// Resets aggregated telemetry counters in `rush --daemon` (or sample state).
fn reset_telemetry((_, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        set_state.update(|rusterm| {
            if let Some(snap) = &mut rusterm.telemetry {
                snap.total_calls = 0;
                snap.rush_inproc_calls = 0;
                snap.rush_daemon_calls = 0;
                snap.rush_ext_calls = 0;
                snap.fallback_zsh_calls = 0;
                snap.fallback_bash_calls = 0;
                snap.fallback_sh_calls = 0;
                snap.blocked_calls = 0;
                snap.m1_no_shell_pct = 0.0;
                snap.m2_inproc_pct = 0.0;
                snap.total_cpu_us = 0;
                snap.total_wall_us = 0;
                snap.estimated_saved_cpu_us = 0;
                snap.total_gate_wait_us = 0;
                snap.top_forms.clear();
                snap.top_fallbacks.clear();
            }
            rusterm.telemetry_scroll = 0;
        });
        if let Some(sessions) = &ui {
            sessions.reset_stats();
        }
    })
}

/// Moves the selected workspace up (`-1`) or down (`+1`).
pub(crate) fn move_selected_workspace((_, set_state): Shared, ui: &Ui, delta: isize) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        set_state.update(|rusterm| {
            let index = rusterm.selected;
            rusterm.move_workspace(index, delta);
            shown = rusterm.shown_live();
        });
        if let Some(sessions) = &ui {
            sessions.focus(shown);
        }
    })
}

/// Requests closing the selected workspace. Pinned workspaces are protected.
/// Opens a confirmation dialog when any session is `Running` or `Waiting`, or
/// is a saved Claude tab that has not resumed yet;
/// closes immediately otherwise.
pub(crate) fn request_close_workspace(shared: Shared, ui: &Ui) -> Action {
    request_close_workspace_at(shared, ui, None)
}

/// Requests closing the workspace at `target_index` (or the selected workspace
/// when `None`). Refuses pinned workspaces.
pub(crate) fn request_close_workspace_at(
    (state, set_state): Shared,
    ui: &Ui,
    target_index: Option<usize>,
) -> Action {
    let ui = ui.clone();
    action(move || {
        let decision = state.with(|rusterm| {
            let index = target_index.unwrap_or(rusterm.selected);
            let workspace = rusterm.workspaces.get(index)?;
            if workspace.pinned {
                return None;
            }
            // These would lose their conversation without a question.
            let cold = workspace.sessions.iter().any(Session::is_still_to_resume);
            Some((index, workspace.active_count() > 0 || cold))
        });
        set_state.update(|rusterm| {
            rusterm.workspace_menu = None;
        });
        let Some((index, has_active)) = decision else {
            return;
        };
        if has_active {
            set_state.update(|rusterm| {
                rusterm.close_confirm = Some(index);
            });
        } else {
            perform_close_workspace(set_state, &ui, index);
        }
    })
}

/// Cancels the close-workspace confirmation dialog.
pub(crate) fn cancel_close_workspace((_, set_state): Shared, ui: &Ui) {
    let mut shown = None;
    set_state.update(|rusterm| {
        rusterm.close_confirm = None;
        shown = rusterm.shown_live();
    });
    if let Some(sessions) = ui {
        sessions.focus(shown);
    }
}

/// Confirms closing the workspace pending confirmation.
pub(crate) fn confirm_close_workspace((state, set_state): Shared, ui: &Ui) {
    let Some(index) = state.with(|rusterm| rusterm.close_confirm) else {
        return;
    };
    perform_close_workspace(set_state, ui, index);
}

fn perform_close_workspace(set_state: WriteSignal<Rusterm>, ui: &Ui, index: usize) {
    let mut to_close = Vec::new();
    set_state.update(|rusterm| {
        to_close = rusterm.close_workspace(index);
        if let Some(sessions) = ui {
            sessions.drop_kept_of_closed(rusterm);
        }
    });
    if let Some(sessions) = ui {
        for id in to_close {
            sessions.close(id);
        }
    }
    show(set_state, ui, |_| {});
}

/// Opens the `⌘F` terminal search bar, focuses its input, and searches the
/// current live tab.
fn open_search((_, set_state): Shared, ui: &Ui, focus: &FocusQueue) -> Action {
    let ui = ui.clone();
    let focus = Rc::clone(focus);
    action(move || {
        let mut query = String::new();
        let mut shown = None;
        let mut telemetry_open = false;
        set_state.update(|rusterm| {
            rusterm.search_open = true;
            query.clone_from(&rusterm.search_query);
            shown = rusterm.shown_live();
            telemetry_open = rusterm.telemetry_open;
        });
        if let Some(live) = ui.as_ref().and_then(|s| shown.and_then(|id| s.live(id))) {
            let matched = live.set_search(&query);
            set_state.update(|rusterm| rusterm.search_match = matched);
        }
        if let Some(sessions) = &ui {
            sessions.start_has_keyboard.set(false);
        }
        if !telemetry_open {
            focus_node(&focus, "terminal-search-input");
        }
    })
}

/// Updates the terminal search query and runs `set_search` on the current tab.
pub(crate) fn update_search_query((_, set_state): Shared, ui: &Ui, text: String) {
    let mut shown = None;
    set_state.update(|rusterm| {
        rusterm.search_query.clone_from(&text);
        shown = rusterm.shown_live();
        if text.is_empty() {
            rusterm.search_match = (0, 0);
        }
    });
    if let Some(live) = ui.as_ref().and_then(|s| shown.and_then(|id| s.live(id))) {
        let matched = live.set_search(&text);
        set_state.update(|rusterm| rusterm.search_match = matched);
    }
}

/// Steps to the next (`forward = true`) or previous (`forward = false`) search
/// match on the current tab.
pub(crate) fn step_search((state, set_state): Shared, ui: &Ui, forward: bool) -> Action {
    let ui = ui.clone();
    action(move || {
        let (open, shown) = state.with(|rusterm| (rusterm.search_open, rusterm.shown_live()));
        if !open {
            return;
        }
        if let Some(live) = ui.as_ref().and_then(|s| shown.and_then(|id| s.live(id))) {
            let matched = live.step_search(forward);
            set_state.update(|rusterm| rusterm.search_match = matched);
        }
    })
}

/// Closes the terminal search bar, clears match highlights on the current tab,
/// and returns focus to the terminal.
pub(crate) fn close_search((_, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        set_state.update(|rusterm| {
            rusterm.search_open = false;
            rusterm.search_match = (0, 0);
            shown = rusterm.shown_live();
        });
        if let Some(sessions) = &ui {
            if let Some(live) = shown.and_then(|id| sessions.live(id)) {
                live.clear_search();
            }
            sessions.focus(shown);
        }
    })
}

/// Adjusts terminal font size (`zoom_in`, `zoom_out`, or `zoom_reset`) and
/// applies it to all live tabs.
fn apply_zoom((_, set_state): Shared, ui: &Ui, apply: fn(&mut Rusterm) -> f32) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut size = FONT_SIZE_DEFAULT;
        set_state.update(|rusterm| {
            size = apply(rusterm);
        });
        if let Some(sessions) = &ui {
            sessions.set_font_size(size);
        }
    })
}

/// Clears the scrollback history of the current live tab (`⌘K`).
fn clear_terminal((state, set_state): Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let (shown, search_open, query) = state.with(|rusterm| {
            (
                rusterm.shown_live(),
                rusterm.search_open,
                rusterm.search_query.clone(),
            )
        });
        if let Some(live) = ui.as_ref().and_then(|s| shown.and_then(|id| s.live(id))) {
            live.clear_scrollback();
            if search_open {
                let matched = live.set_search(&query);
                set_state.update(|rusterm| rusterm.search_match = matched);
            }
        }
    })
}

/// The keys of the window. Command and a digit selects a workspace; Command
/// and an arrow, or Command, Shift and a bracket, moves between tabs.
fn shortcuts(
    state: ReadSignal<Rusterm>,
    set_state: WriteSignal<Rusterm>,
    ui: &Ui,
    focus: &FocusQueue,
) -> Vec<Shortcut<Action>> {
    let command = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    let command_shift = Modifiers {
        shift: true,
        ..command
    };
    let command_alt = Modifiers {
        alt: true,
        ..command
    };
    let key = |text: &str| Key::Character(text.to_owned());
    let to = |apply: fn(&mut Rusterm)| select(set_state, ui, apply);
    let shared = (state, set_state);
    // The tabs are behind the report: a key would change what nobody sees.
    if state.with(|h| h.arrived.is_some()) {
        return Vec::new();
    }
    if let Some(id) = state.with(|h| h.panel.login) {
        let live = ui.as_ref().and_then(|s| s.live(id));
        let copy = live.clone();
        return vec![
            Shortcut::new(key("w"), command, profile_view::cancel_login(shared, ui)),
            Shortcut::new(
                key("c"),
                command,
                action(move || {
                    if let Some(l) = &copy {
                        l.copy()
                    }
                }),
            ),
            Shortcut::new(
                key("v"),
                command,
                action(move || {
                    if let Some(l) = &live {
                        l.paste()
                    }
                }),
            ),
        ];
    }
    let mut shortcuts = vec![
        Shortcut::new(key("j"), command, next_waiting(shared, ui)),
        Shortcut::new(key("j"), command_shift, to(Rusterm::select_waiting_any)),
        Shortcut::new(key("J"), command_shift, to(Rusterm::select_waiting_any)),
        Shortcut::new(key("p"), command, toggle_picker(shared, ui)),
        Shortcut::new(key("t"), command, open_tab(shared, ui)),
        Shortcut::new(key("t"), command_shift, reopen_closed_tab(shared, ui)),
        Shortcut::new(key("T"), command_shift, reopen_closed_tab(shared, ui)),
        Shortcut::new(key("t"), command_alt, open_quick_tab_picker(shared, ui)),
        Shortcut::new(key("T"), command_alt, open_quick_tab_picker(shared, ui)),
        Shortcut::new(key("w"), command, close_tab(shared, ui, None)),
        Shortcut::new(key("f"), command, open_search(shared, ui, focus)),
        Shortcut::new(key("g"), command, step_search(shared, ui, true)),
        Shortcut::new(key("g"), command_shift, step_search(shared, ui, false)),
        Shortcut::new(key("G"), command_shift, step_search(shared, ui, false)),
        Shortcut::new(key("="), command, apply_zoom(shared, ui, Rusterm::zoom_in)),
        Shortcut::new(key("+"), command, apply_zoom(shared, ui, Rusterm::zoom_in)),
        Shortcut::new(
            key("="),
            command_shift,
            apply_zoom(shared, ui, Rusterm::zoom_in),
        ),
        Shortcut::new(
            key("+"),
            command_shift,
            apply_zoom(shared, ui, Rusterm::zoom_in),
        ),
        Shortcut::new(key("-"), command, apply_zoom(shared, ui, Rusterm::zoom_out)),
        Shortcut::new(
            key("0"),
            command,
            apply_zoom(shared, ui, Rusterm::zoom_reset),
        ),
        Shortcut::new(key("k"), command, clear_terminal(shared, ui)),
        Shortcut::new(key(","), command, open_app_settings(shared, ui)),
        Shortcut::new(key("i"), command, toggle_inspector(shared, ui)),
        Shortcut::new(key("m"), command_shift, toggle_telemetry(shared, ui)),
        Shortcut::new(key("M"), command_shift, toggle_telemetry(shared, ui)),
        Shortcut::new(Key::ArrowLeft, command, to(Rusterm::previous_tab)),
        Shortcut::new(Key::ArrowRight, command, to(Rusterm::next_tab)),
        Shortcut::new(Key::ArrowUp, command, to(Rusterm::previous_workspace)),
        Shortcut::new(Key::ArrowDown, command, to(Rusterm::next_workspace)),
        Shortcut::new(
            Key::ArrowLeft,
            command_shift,
            move_selected_tab(shared, ui, -1),
        ),
        Shortcut::new(
            Key::ArrowRight,
            command_shift,
            move_selected_tab(shared, ui, 1),
        ),
        Shortcut::new(
            Key::ArrowUp,
            command_shift,
            move_selected_workspace(shared, ui, -1),
        ),
        Shortcut::new(
            Key::ArrowDown,
            command_shift,
            move_selected_workspace(shared, ui, 1),
        ),
    ];
    for digit in 1..=9 {
        shortcuts.push(Shortcut::new(
            key(&digit.to_string()),
            command,
            select_workspace_at(state, set_state, ui, digit - 1),
        ));
    }
    // Control added to the keys of the workspaces: the same for profiles.
    let command_control = Modifiers {
        control: true,
        ..command
    };
    for digit in 1..=9 {
        shortcuts.push(Shortcut::new(
            key(&digit.to_string()),
            command_control,
            profile_view::switch_by_key(shared, ui, move |_| digit - 1),
        ));
    }
    for (arrow, forward) in [(Key::ArrowUp, false), (Key::ArrowDown, true)] {
        shortcuts.push(Shortcut::new(
            arrow,
            command_control,
            profile_view::switch_by_key(shared, ui, move |h| {
                step(h.profile_index, h.profiles.len(), forward)
            }),
        ));
    }
    // Shift changes the character the layout reports, so both forms are listed.
    for (previous, next) in [("[", "]"), ("{", "}")] {
        shortcuts.push(Shortcut::new(
            key(previous),
            command_shift,
            to(Rusterm::previous_tab),
        ));
        shortcuts.push(Shortcut::new(
            key(next),
            command_shift,
            to(Rusterm::next_tab),
        ));
    }
    // Fallback when focus is outside a text field. The terminal's own
    // hidden IME field handles clipboard chords in Live::input_view.
    // Not while the session name field has the chord.
    if state.with(|rusterm| {
        !rusterm.has_modal_open()
            && !rusterm.search_open
            && !rusterm.shell_panel.chord_in_field.take()
    }) {
        let ui_copy = ui.clone();
        shortcuts.push(Shortcut::new(
            key("c"),
            command,
            action(move || {
                if let (Some(sessions), Some(id)) = (&ui_copy, state.with(Rusterm::shown_live)) {
                    if let Some(live) = sessions.live(id) {
                        live.copy();
                    }
                }
            }),
        ));
        let ui_paste = ui.clone();
        shortcuts.push(Shortcut::new(
            key("v"),
            command,
            action(move || {
                if let (Some(sessions), Some(id)) = (&ui_paste, state.with(Rusterm::shown_live)) {
                    if let Some(live) = sessions.live(id) {
                        live.paste();
                    }
                }
            }),
        ));
    }
    // Only bind Escape as an application shortcut when a non-modal overlay
    // (telemetry, search bar, or narrow Inspector overlay) or an active
    // Inspector section drag is open and no modal dialog is active; when a
    // modal dialog is open, Escape must pass through to Surface's Event::Cancel.
    if state.with(|rusterm| {
        !rusterm.has_modal_open()
            && (rusterm.has_active_section_drag()
                || rusterm.telemetry_open
                || rusterm.search_open
                || rusterm.inspector_overlay())
    }) {
        let ui = ui.clone();
        shortcuts.push(Shortcut::new(
            Key::Escape,
            Modifiers::default(),
            action(move || {
                let (cancel_drag_now, close_telemetry_now, close_search_now, close_overlay_now) =
                    state.with(|rusterm| {
                        if rusterm.has_modal_open() {
                            (false, false, false, false)
                        } else if rusterm.has_active_section_drag() {
                            (true, false, false, false)
                        } else if rusterm.telemetry_open {
                            (false, true, false, false)
                        } else if rusterm.search_open {
                            (false, false, true, false)
                        } else if rusterm.inspector_overlay() {
                            (false, false, false, true)
                        } else {
                            (false, false, false, false)
                        }
                    });
                if cancel_drag_now {
                    set_state.update(Rusterm::cancel_section_drag);
                } else if close_telemetry_now {
                    let mut shown = None;
                    set_state.update(|rusterm| {
                        rusterm.telemetry_open = false;
                        shown = rusterm.shown_live();
                    });
                    if let Some(sessions) = &ui {
                        sessions.set_telemetry_open(false);
                        sessions.focus(shown);
                    }
                } else if close_search_now {
                    let mut shown = None;
                    set_state.update(|rusterm| {
                        rusterm.search_open = false;
                        rusterm.search_match = (0, 0);
                        shown = rusterm.shown_live();
                    });
                    if let Some(sessions) = &ui {
                        if let Some(live) = shown.and_then(|id| sessions.live(id)) {
                            live.clear_search();
                        }
                        sessions.focus(shown);
                    }
                } else if close_overlay_now {
                    let mut shown = None;
                    set_state.update(|rusterm| {
                        rusterm.inspector_overlay_open = false;
                        shown = rusterm.shown_live();
                    });
                    if let Some(sessions) = &ui {
                        sessions.focus(shown);
                    }
                }
            }),
        ));
    }
    shortcuts
}

/// `⌘J`: unlock a safe cancellation notice straight into the next queued
/// question on this tab, or jump to the next tab that waits, opening its
/// Inspector and unfolding `Questions` when an ask request is waiting.
fn next_waiting(state: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut prev_cur = None;
        let mut unlocked_here = false;
        let mut jumped_to_ask = false;
        state.1.update(|h| {
            prev_cur = h
                .current()
                .and_then(Workspace::current)
                .and_then(|s| s.live);
            if let Some(cur) = prev_cur {
                if h.asks.notice_locked.contains(&cur) && h.asks.of(cur).is_some() {
                    unlocked_here = ask::window::unlock_notice(h, cur);
                    if h.inspector_fits() {
                        h.inspector_open = true;
                    } else {
                        h.inspector_overlay_open = true;
                    }
                    h.open_questions_for_jump(cur);
                    jumped_to_ask = true;
                }
            }
        });
        if !unlocked_here {
            show(state.1, &ui, |h| {
                if let Some(prev) = prev_cur {
                    h.asks.notice_locked.remove(&prev);
                }
                h.select_next_waiting();
                if let Some(cur) = h
                    .current()
                    .and_then(Workspace::current)
                    .and_then(|s| s.live)
                {
                    let unlocked = ask::window::unlock_notice(h, cur);
                    if h.asks.of(cur).is_some() {
                        if !unlocked {
                            ask::window::arm_enter_guard(h, cur);
                        }
                        if h.inspector_fits() {
                            h.inspector_open = true;
                        } else {
                            h.inspector_overlay_open = true;
                        }
                        h.open_questions_for_jump(cur);
                        jumped_to_ask = true;
                    }
                }
            });
        }
        if let Some(sessions) = &ui {
            if let Some(node) = state.0.with(ask::window::first_node) {
                sessions.focus_node(&node);
                sessions.reveal_node_in_all(&node);
            } else if jumped_to_ask {
                sessions.scroll_to_child_top("inspector-scroll", "inspector-section-questions");
            }
        }
    })
}

/// Sets, switches, or unsets the current workspace's designated console tab (#499).
fn toggle_workspace_console((state, set_state): Shared, ui: &Ui, index: usize) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut transition = None;
        set_state.update(|rusterm| {
            rusterm.tab_menu = None;
            let profile_idx = rusterm.profile_index;
            let ws_idx = rusterm.selected;
            let old = rusterm
                .resolve_workspace_console(profile_idx, ws_idx)
                .live();
            let Some(ws) = rusterm.workspaces.get_mut(ws_idx) else {
                return;
            };
            let Some(tab) = ws.sessions.get(index) else {
                return;
            };
            let clicked_id = tab.tab_id.clone();
            let clicked_live = tab
                .live
                .filter(|_| tab.exit.is_none() && tab.tty_parent.is_none());
            if ws.console_tab_id.as_deref() == Some(clicked_id.as_str()) {
                ws.console_tab_id = None;
                transition = old.map(|old_id| (old_id, None));
            } else {
                if tab.tty_parent.is_some() {
                    return;
                }
                ws.console_tab_id = Some(clicked_id);
                if let Some(old_id) = old.filter(|&id| clicked_live != Some(id)) {
                    transition = Some((old_id, clicked_live));
                }
            }
        });
        if let (Some(sessions), Some((old_id, next))) = (&ui, transition) {
            match next {
                Some(new_id) => {
                    ask::window::on_console_switched((state, set_state), sessions, old_id, new_id)
                }
                None => ask::window::on_console_unset((state, set_state), sessions, old_id),
            }
        }
    })
}

fn handle_control_request(
    shared: Shared,
    sessions: &Rc<Sessions>,
    envelope: control::ControlEnvelope,
) {
    // A disconnected client sends its cancellation once. Always accept it, or
    // the temporary terminal would stay open without a caller.
    if envelope
        .tty_client
        .as_ref()
        .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
    {
        tty::handle(shared, sessions, envelope);
        return;
    }
    // As for a private terminal: the caller of a question says it once.
    if envelope.request.method == ask::LEFT {
        ask::window::left(shared, sessions, &envelope.request.params);
        return;
    }
    if envelope.request.method == ask::SENT {
        ask::window::sent(shared, sessions, &envelope.request.params);
        return;
    }
    let call = &envelope.call;
    // A text begins when it is typed, which can be later.
    let goes_on = match &*envelope.request.method {
        "tab.send" | "msg.send" => !call.is_gone(),
        _ => call.begin(),
    };
    if !goes_on {
        return;
    }
    if let Err(err) =
        check_read_only_tab_access(shared, &envelope.request.method, &envelope.request.params)
    {
        let _ = envelope
            .reply
            .send(control::ControlResponse::err(envelope.request.id, err));
        return;
    }
    if envelope.request.method == "app.restart" {
        let id = envelope.request.id.clone();
        let ending = restart_window::ending(shared, sessions);
        if ending.total() > 0 {
            shared.1.update(|h| {
                // A question already on screen keeps its place.
                h.restart_ask.get_or_insert_with(|| {
                    stop_check::Ask::new(stop_check::Stop::WouldEnd(ending))
                });
            });
            let body = serde_json::json!({ "needs_confirm": ending.total() });
            let _ = envelope.reply.send(control::ControlResponse::ok(id, body));
        } else {
            restart_window::start(Some((envelope.reply.clone(), id)));
        }
        return;
    }
    if shared.0.with(|h| h.panel.login.is_some()) {
        let _ = envelope.reply.send(control::ControlResponse::err(
            envelope.request.id,
            "Private sign-in in progress",
        ));
        return;
    }
    if envelope.request.method == ask::METHOD {
        ask::window::take(shared, envelope);
        return;
    }
    if envelope.request.method == "tty.run" {
        if envelope.request.params.get("_caller").is_some_and(|c| {
            shared.0.with(|h| {
                c["profile_id"] != h.profile.id
                    || c["session_id"] != envelope.request.params["caller"]
            })
        }) {
            let _ = envelope.reply.send(control::ControlResponse::err(
                envelope.request.id,
                "Switch to the caller’s profile to open a private TTY",
            ));
            return;
        }
        tty::handle(shared, sessions, envelope);
        return;
    }
    let result = scoped_control(
        shared,
        sessions,
        &envelope.request.method,
        &envelope.request.params,
        &envelope.call,
    );
    let pending = later::Pending {
        id: envelope.request.id,
        reply: envelope.reply,
        call: envelope.call,
    };
    later::answer(shared, sessions, pending, result);
}

/// Returns whether `params["_caller"]` names a read-only tab (#515, Rule 12).
///
/// Until #446 authenticates the caller tab from the OS connection, this uses
/// `params["_caller"]` as a guard against mistakes (not a security boundary).
/// Requests without a tab identity cannot be attributed and return `false`.
fn is_caller_read_only(rusterm: &Rusterm, params: &serde_json::Value) -> bool {
    let Some(caller) = params.get("_caller") else {
        return false;
    };
    let Some(sid) = caller.get("session_id").and_then(serde_json::Value::as_u64) else {
        return false;
    };
    let Some(p) = rusterm.owner(sid) else {
        return false;
    };
    if let Some(pid) = caller.get("profile_id").and_then(serde_json::Value::as_str) {
        if pid != rusterm.profiles[p].profile.id {
            return false;
        }
    }
    rusterm.profiles[p]
        .workspaces
        .iter()
        .flat_map(|w| &w.sessions)
        .find(|s| s.live == Some(sid))
        .is_some_and(|s| s.read_only)
}

/// Single entry point checking whether `_caller` names a read-only tab and,
/// if so, enforcing [`roles::CONTROL_METHODS_READ_ONLY_TABLE`] (#515, Rule 12).
///
/// Until #446 authenticates the caller tab from the OS connection, this uses
/// `params["_caller"]` as a guard against mistakes (not a security boundary).
/// Requests without a tab identity cannot be attributed and pass through.
fn check_read_only_tab_access(
    shared: Shared,
    method: &str,
    params: &serde_json::Value,
) -> Result<(), String> {
    let is_read_only = shared.0.with(|h| is_caller_read_only(h, params));
    if is_read_only {
        roles::check_read_only_caller_method(method, params)
    } else {
        Ok(())
    }
}

/// The profile of the tab that `params` name by its stable id.
fn named_profile(rusterm: &Rusterm, params: &serde_json::Value) -> Option<usize> {
    ["session_id", "target", "to"].iter().find_map(|key| {
        let TabRef::Id(id) = TabRef::parse(params.get(key)?.as_str()?.trim())? else {
            return None;
        };
        rusterm.profiles.iter().position(|profile| {
            profile
                .workspaces
                .iter()
                .any(|w| w.sessions.iter().any(|tab| tab.tab_id == id))
        })
    })
}

/// Even an agent in a hidden PTY must resolve local workspace names, tab
/// indices, messages and the undo stack in the caller's profile. The UI
/// thread serializes requests. Batch the temporary lookup context so that
/// neither the renderer nor the persistence effects observe a change of focus.
fn scoped_control(
    shared: Shared,
    sessions: &Rc<Sessions>,
    method: &str,
    params: &serde_json::Value,
    call: &control::Call,
) -> Result<Reply, String> {
    if params.get("_caller").is_none() {
        for flag in ["workspace_from_env", "caller_workspace_from_env"] {
            if params.get(flag).and_then(serde_json::Value::as_bool) == Some(true) {
                return Err(format!(
                    "missing caller identity for {flag}; cannot determine its current workspace"
                ));
            }
        }
    }
    let (current, target) = shared.0.with(|h| {
        let current = h.profile_index;
        let pinned_id = match params.get("profile_id") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| "parameter 'profile_id' must be a string.".to_owned())?,
            ),
        };
        let Some(caller) = params.get("_caller") else {
            if let Some(id) = pinned_id {
                let target = h
                    .profiles
                    .iter()
                    .position(|p| p.profile.id == id)
                    .ok_or_else(|| format!("Unknown profile_id: {id}"))?;
                return Ok((current, target));
            }
            // A tab id names one tab of any profile. Numbers, names and
            // workspaces are those of the selected profile.
            return Ok((current, named_profile(h, params).unwrap_or(current)));
        };
        let id = caller["session_id"]
            .as_u64()
            .ok_or_else(|| "Invalid caller".to_owned())?;
        let p = h
            .owner(id)
            .ok_or_else(|| "Unknown originating session".to_owned())?;
        if caller["profile_id"] != h.profiles[p].profile.id {
            return Err("Caller profile mismatch".to_owned());
        }
        if let Some(pinned) = pinned_id {
            if pinned != h.profiles[p].profile.id {
                return Err("Caller profile mismatch".to_owned());
            }
        }
        if method == "profile.select" {
            return Err("Profile switching requires an external client".to_owned());
        }
        if method == "config.auto_nudge" && params.get("enabled").is_some() && h.profiles.len() > 1
        {
            return Err("Global settings require an external client".to_owned());
        }
        Ok((current, p))
    })?;
    if current == target {
        return dispatch_control(shared, sessions, method, params, call);
    }
    // Focusing a tab shows it, so the window goes to its profile.
    if method == "tab.focus" && params.get("_caller").is_none() {
        if shared.0.with(Rusterm::has_modal_open) {
            return Err("Close the current dialog before switching profiles".to_owned());
        }
        show(shared.1, &Some(sessions.clone()), |h| {
            h.select_profile(target)
        });
        return dispatch_control(shared, sessions, method, params, call);
    }
    later::in_profile(shared, sessions, target, || {
        dispatch_control(shared, sessions, method, params, call)
    })
}

fn warn_profile_roles(saved: &Saved) {
    for desk in std::iter::once(&saved.active).chain(&saved.inactive) {
        for warning in desk.profile.roles.warnings() {
            eprintln!("{CLI}: warning: profile {:?}: {warning}", desk.profile.name);
        }
    }
}

fn describe_profile(p: &ProfileState) -> serde_json::Value {
    let mut out = serde_json::json!({
        "profile_id": p.profile.id,
        "name": p.profile.name,
        "auth_source": p.profile.source,
        "workspace_count": p.workspaces.len(),
        "waiting": p.waiting(),
        "auto_nudge": p.profile.features.auto_nudge.as_str(),
        "roles": p.profile.roles.describe(),
    });
    if let Some(raw) = p.profile.roles.raw_value() {
        out["roles_raw"] = raw.clone();
    }
    out
}

fn describe_profile_roles(p: &ProfileState) -> serde_json::Value {
    let mut out = serde_json::json!({
        "profile_id": p.profile.id,
        "name": p.profile.name,
        "roles": p.profile.roles.describe(),
    });
    let warnings = p.profile.roles.warnings();
    if !warnings.is_empty() {
        out["warnings"] = serde_json::json!(warnings);
    }
    if let Some(raw) = p.profile.roles.raw_value() {
        out["roles_raw"] = raw.clone();
    }
    out
}

fn rpc_profile_roles(
    (state, set_state): Shared,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let asked_profile = match params.get("profile") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or("parameter 'profile' must be a string.")?),
    };
    let action = match params.get("action") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or("parameter 'action' must be a string.")?),
    };
    let target = state.with(|h| {
        if let Some(caller) = params.get("_caller") {
            let id = caller["session_id"].as_u64().ok_or("Invalid caller")?;
            let owner = h.owner(id).ok_or("Unknown originating session")?;
            if let Some(asked) = asked_profile {
                let p = &h.profiles[owner];
                if asked != p.profile.id && asked != p.profile.name {
                    return Err("Managed tabs can only access their own profile.".to_owned());
                }
            }
            Ok(owner)
        } else if let Some(asked) = asked_profile {
            h.profiles
                .iter()
                .position(|p| p.profile.id == asked)
                .or_else(|| h.profiles.iter().position(|p| p.profile.name == asked))
                .ok_or_else(|| format!("Unknown profile: {asked}"))
        } else {
            Ok(h.profile_index)
        }
    })?;

    match action {
        None => Ok(state.with(|h| describe_profile_roles(&h.profiles[target]))),
        Some("set") => {
            let raw_role = params
                .get("role")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing required parameter 'role'")?;
            let role = roles::AgentRole::parse(raw_role)
                .ok_or_else(|| roles::unknown_role_error(raw_role))?;
            let agent = params
                .get("agent")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing required parameter 'agent'")?;
            let model = match params.get("model") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(v.as_str().ok_or("'model' must be a string")?),
            };
            let effort = match params.get("effort") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(v.as_str().ok_or("'effort' must be a string")?),
            };
            // Syntax-only check on the UI thread; full catalog validation runs in CLI.
            agent_catalog::check_syntax(agent, model, effort)?;
            let mut err = None;
            set_state.update(|h| {
                if let Err(e) = h.profiles[target]
                    .profile
                    .roles
                    .set(role, agent, model, effort)
                {
                    err = Some(e);
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
            let mut out = state.with(|h| describe_profile_roles(&h.profiles[target]));
            if let Some(warn) = roles::persistent_warning(agent, effort) {
                let mut list = out
                    .get("warnings")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                list.push(serde_json::json!(warn));
                out["warnings"] = serde_json::Value::Array(list);
            }
            Ok(out)
        }
        Some("reset") => {
            let raw_role = params
                .get("role")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing required parameter 'role'")?;
            let role = roles::AgentRole::parse(raw_role)
                .ok_or_else(|| roles::unknown_role_error(raw_role))?;
            set_state.update(|h| {
                h.profiles[target].profile.roles.reset(role);
            });
            Ok(state.with(|h| describe_profile_roles(&h.profiles[target])))
        }
        Some(other) => Err(format!(
            "unknown action {other:?}; expected 'set' or 'reset'."
        )),
    }
}

fn dispatch_control(
    shared: Shared,
    sessions: &Rc<Sessions>,
    method: &str,
    params: &serde_json::Value,
    call: &control::Call,
) -> Result<Reply, String> {
    let params = &match resolve_tab_refs(shared, sessions, method, params)? {
        Resolved::Now(params) => params,
        Resolved::WithShell(tab_id) => {
            let nothing = match method {
                "tab.send" | "msg.send" => "nothing was typed",
                _ => "nothing was done with it yet",
            };
            call.nothing_yet(format!("the shell of the tab is still starting; {nothing}"));
            return Ok(after_its_shell(tab_id, method, params));
        }
    };
    // A temporary TTY tab is private: apart from its status, no method that
    // names it may touch it.
    if method != "tab.status" {
        for key in ["session_id", "target", "to"] {
            let named = params.get(key).and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            });
            if let Some(id) = named {
                sessions.check_control_access(id)?;
            }
        }
    }
    match method {
        "tab.send" => rpc_tab_send(shared, sessions, params, call),
        "msg.send" => rpc_msg_send(shared, sessions, params, call),
        "tab.read" => rpc_tab_read(shared.0, sessions, params),
        "workspace.discover" => rpc_workspace_discover(shared.0, sessions, params),
        "workspace.update" => shell_commands::workspace_update(shared, sessions, params, call),
        "workspace.list" | "workspace.select" | "workspace.pin" | "workspace.move"
        | "workspace.sort" => answer_control(shared, sessions, method, params).map(with_kinds),
        "tab.open" => shell_commands::tab_open(shared, sessions, params, call),
        "workspace.create" => shell_commands::workspace_create(shared, sessions, params, call),
        "tab.reopen" => shell_commands::tab_reopen(shared, sessions, call),
        "tab.close" => rpc_tab_close(shared, sessions, params, call),
        _ => answer_control(shared, sessions, method, params).map(Reply::Now),
    }
}

fn answer_control(
    shared: Shared,
    sessions: &Rc<Sessions>,
    method: &str,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    match method {
        "profile.current" => Ok(shared.0.with(|h| describe_profile(h))),
        "profile.roles" => rpc_profile_roles(shared, params),
        "profile.list" => Ok(shared.0.with(|h| {
            let list: Vec<_> = h
                .profiles
                .iter()
                .enumerate()
                .filter(|(i, _)| params.get("_caller").is_none() || *i == h.profile_index)
                .map(|(_, p)| describe_profile(p))
                .collect();
            serde_json::json!({"profiles":list,"selected":h.profile.id})
        })),
        "profile.select" => {
            let target = params["profile"]
                .as_str()
                .ok_or("Expected profile name or ID")?;
            let index = shared.0.with(|h| {
                if h.has_modal_open() {
                    return Err("Close the current dialog before switching profiles");
                }
                h.profiles
                    .iter()
                    .position(|p| p.profile.id == target)
                    .or_else(|| h.profiles.iter().position(|p| p.profile.name == target))
                    .ok_or("Unknown profile")
            })?;
            show(shared.1, &Some(sessions.clone()), |h| {
                h.select_profile(index)
            });
            Ok(shared.0.with(|h| describe_profile(h)))
        }
        "config.auto_nudge" => rpc_config_auto_nudge(shared, sessions, params),
        "workspace.list" => rpc_workspace_list(shared.0, params),
        "workspace.select" => rpc_workspace_select(shared, sessions, params),
        "workspace.pin" => rpc_workspace_pin(shared, sessions, params),
        "workspace.move" => rpc_workspace_move(shared, sessions, params),
        "workspace.sort" => rpc_workspace_sort(shared, sessions, params),
        "tab.list" => rpc_tab_list(shared.0, sessions, params),
        "tab.focus" => rpc_tab_focus(shared, sessions, params),
        "tab.pin" => rpc_tab_pin(shared, sessions, params),
        "tab.rename" => rpc_tab_rename(shared, sessions, params),
        "tab.move" => rpc_tab_move(shared, sessions, params),
        "tab.sort" => rpc_tab_sort(shared, sessions, params),
        "tab.closed" => rpc_tab_closed(shared.0, sessions),
        "tab.status" => rpc_tab_status(shared.0, sessions, params),
        "tab.wait" => rpc_tab_status(shared.0, sessions, params),
        "tab.auto_nudge" => rpc_tab_auto_nudge(shared, sessions, params),
        "msg.history" => shared.0.with(|h| rpc_msg_history(params, h)),
        "msg.queue" => shared.0.with(|h| rpc_msg_queue(params, h)),
        "msg.next" => rpc_msg_next(shared, params),
        "msg.withdraw" => rpc_msg_withdraw(shared, params),
        other => Err(format!("unknown control method: {other}")),
    }
}

/// The place of the tab with the stable id `id`.
fn find_tab(rusterm: &Rusterm, id: &str) -> Option<(usize, usize)> {
    rusterm
        .workspaces
        .iter()
        .enumerate()
        .find_map(|(ws_idx, ws)| {
            let tab_idx = ws.sessions.iter().position(|s| s.tab_id == id)?;
            Some((ws_idx, tab_idx))
        })
}

/// The id of the tab that a question for the history names: a message can be
/// older than the number of its tab.
const NAMED_TAB: &str = "_tab_id";

/// The one place that reads a tab `<id>`: it puts the number of the tab where
/// `params` name it by its stable id, so that the methods know numbers only.
/// A restored tab with no shell has no number. A Claude tab that has not
/// started has nothing to read, so it stays as it is, and starts for a text
/// later; for a plain shell, those methods start it.
fn resolve_tab_refs(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    method: &str,
    params: &serde_json::Value,
) -> Result<Resolved, String> {
    let mut params = params.clone();
    state.with(|rusterm| resolve_caller_workspace_name(rusterm, &params))?;
    let Some(object) = params.as_object_mut() else {
        return Ok(Resolved::Now(params));
    };
    for key in ["session_id", "target", "to"] {
        let Some(raw) = object.get(key).and_then(serde_json::Value::as_str) else {
            continue;
        };
        let id = match TabRef::parse(raw.trim()) {
            Some(TabRef::Id(id)) => id,
            Some(TabRef::Number(number)) if key == "session_id" => {
                object.insert(key.to_owned(), number.into());
                continue;
            }
            None if key == "session_id" => {
                return Err(format!(
                    "'session_id' must be a tab number or a tab id, not {raw:?}"
                ));
            }
            _ => continue,
        };
        let found = state.with(|rusterm| {
            let (ws_idx, tab_idx) = find_tab(rusterm, &id)?;
            let live = rusterm.workspaces[ws_idx].sessions[tab_idx].live;
            Some((ws_idx, tab_idx, live))
        });
        let Some((ws_idx, tab_idx, live)) = found else {
            // A text for a conversation that is being reopened is held.
            if matches!(method, "tab.send" | "msg.send")
                && state.with(|h| h.reopens_a_conversation(&id))
            {
                continue;
            }
            return Err(format!("no tab with id {id}"));
        };
        if method == "msg.history" {
            object.insert(NAMED_TAB.to_owned(), id.clone().into());
        }
        let number = match live {
            Some(number) => number,
            // These name a tab without its shell, too.
            None if matches!(
                method,
                "tab.status"
                    | "tab.wait"
                    | "tab.focus"
                    | "tab.close"
                    | "tab.pin"
                    | "tab.rename"
                    | "tab.move"
                    | "tab.auto_nudge"
            ) =>
            {
                continue
            }
            // It has no messages, and reading them starts nothing.
            None if method == "msg.history" => SessionId::MAX,
            // It starts for a text, which waits for its Claude.
            None if matches!(method, "tab.send" | "msg.send")
                && state.with(|h| h.text_must_wait(&id)) =>
            {
                continue
            }
            None if state.with(|h| h.workspaces[ws_idx].sessions[tab_idx].has_conversation()) => {
                return Err(state.with(|h| not_started(&h.workspaces[ws_idx].sessions[tab_idx])));
            }
            None => {
                // A plain shell is started without being shown. It is not
                // started twice, and the command goes on when it is there.
                set_state.update(|h| h.start_tab(&id, None, sessions));
                let live = state.with(|h| h.workspaces[ws_idx].sessions[tab_idx].live);
                let Some(number) = live else {
                    return Ok(Resolved::WithShell(id));
                };
                number
            }
        };
        let value = match key {
            "session_id" => number.into(),
            _ => number.to_string().into(),
        };
        object.insert(key.to_owned(), value);
    }
    Ok(Resolved::Now(params))
}

/// What `params` say after their tab ids were read.
enum Resolved {
    Now(serde_json::Value),
    /// The shell of the tab with this id is still starting.
    WithShell(String),
}

/// The same command again, in the profile of the tab, when its shell is there.
fn after_its_shell(tab_id: String, method: &str, params: &serde_json::Value) -> Reply {
    let (method, params, of) = (method.to_owned(), params.clone(), tab_id.clone());
    Reply::WithShell(
        of,
        Box::new(move |shared, sessions, call| {
            // The command begins here, and the note of the wait is over. It is
            // taken away first: a time-out that still had it has set its flag.
            call.exists("");
            if call.timed_out() {
                return Err("the caller did not wait; nothing was done".to_owned());
            }
            let shown = shared.0.with(|h| h.profile_index);
            let profile = shared.0.with(|h| h.profile_of_tab(&tab_id));
            later::in_profile(shared, sessions, profile.unwrap_or(shown), || {
                dispatch_control(shared, sessions, &method, &params, call)
            })
        }),
    )
}

fn status_str(status: Status) -> &'static str {
    match status {
        Status::Running => "running",
        Status::Waiting => "waiting",
        Status::Failed => "failed",
        Status::Done => "done",
        Status::Idle => "idle",
    }
}

fn exit_json(exit: Option<ExitStatus>) -> serde_json::Value {
    match exit {
        None => serde_json::Value::Null,
        Some(ExitStatus::Code(code)) => serde_json::json!({ "code": code }),
        Some(ExitStatus::Signal(signal)) => serde_json::json!({ "signal": signal }),
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The answer of a command with one workspace or a list of them, with the kind
/// of each folder. The disk is read on a thread: it can be late.
fn with_kinds(mut answer: serde_json::Value) -> Reply {
    Reply::Later(Box::new(move |_| {
        let all = match answer.get_mut("workspaces") {
            Some(serde_json::Value::Array(all)) => all,
            _ => std::slice::from_mut(&mut answer),
        };
        for ws in all {
            let folder = ws["folder"].as_str().map(Path::new);
            ws["kind"] = folder.map_or("folder", discover::workspace_kind).into();
        }
        Ok(answer)
    }))
}

/// Without the kind of the folder, see [`with_kinds`].
fn workspace_info_json(rusterm: &Rusterm, index: usize) -> Option<serde_json::Value> {
    let ws = rusterm.workspaces.get(index)?;
    Some(serde_json::json!({
        "index": index,
        "name": ws.name,
        "profile_id":rusterm.profile.id,
        "folder": ws.folder.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "selected": rusterm.selected == index,
        "pinned": ws.pinned,
        "tab_sort": ws.tab_sort.as_str(),
        "auto_nudge": ws.features.auto_nudge.as_str(),
        "worktree_layout": ws.worktree_layout,
        "tab_count": ws.sessions.len(),
        "failed": ws.count(Status::Failed),
        "waiting": ws.count(Status::Waiting),
        "running": ws.count(Status::Running),
        "done": ws.count(Status::Done),
    }))
}

fn tab_info_json(
    rusterm: &Rusterm,
    sessions: &Sessions,
    ws_idx: usize,
    tab_idx: usize,
) -> Option<serde_json::Value> {
    let ws = rusterm.workspaces.get(ws_idx)?;
    let session = ws.sessions.get(tab_idx)?;
    let active = rusterm.selected == ws_idx && ws.selected == tab_idx;

    let (
        path,
        folder,
        branch,
        program,
        status,
        block_kind,
        task_summary,
        exit,
        claude_session_id,
        session_name,
    ) = if let Some(live) = session
        .live
        .filter(|_| session.tty_parent.is_none())
        .and_then(|id| sessions.live(id))
    {
        let live_path = live.folder();
        let live_folder = sessions.shown_folder(&live_path);
        let live_branch = live.branch();
        let live_exit = live.exit();
        let report = live.status();
        let detected_claude = live.claude_session();
        let next = resolved_session_update(
            session,
            live_exit,
            report.as_ref(),
            detected_claude.as_ref(),
        );
        (
            Some(live_path),
            live_folder,
            live_branch,
            next.program,
            next.status,
            next.block_kind,
            next.task_summary,
            next.exit,
            next.claude_session_id,
            next.session_name,
        )
    } else {
        (
            session.path.clone(),
            session.folder.clone(),
            session.branch.clone(),
            session.program,
            session.status,
            session.block_kind,
            session.task_summary.clone(),
            session.exit,
            session.claude_session_id.clone(),
            session.session_name.clone(),
        )
    };

    let name = {
        let trimmed = folder.trim_end_matches('/');
        match trimmed.rsplit('/').next() {
            Some(last) if !last.is_empty() => last.to_owned(),
            _ => folder.clone(),
        }
    };

    // A question that waits comes before what the program reports.
    let independent_wait = status == Status::Waiting
        && matches!(block_kind, Some(BlockKind::Permission | BlockKind::Auth));
    let status = match session.asking {
        true => Status::Waiting,
        false if session.forwarded_waiting && status == Status::Waiting && !independent_wait => {
            Status::Running
        }
        false => status,
    };
    let (auto_nudge_effective, auto_nudge_source) = rusterm.resolve_auto_nudge(ws_idx, tab_idx);
    let live = session.live.and_then(|id| sessions.live(id));
    let unsent = live.as_ref().is_some_and(|l| l.agy_nothing_sent());
    let behind = program == Program::Shell && live.is_some_and(|l| l.agy_there());
    // `null` for a tab without `agy`.
    let agy_comes_back = match program {
        Program::Agy => Some(session.runs_agy() || unsent),
        _ => behind.then(|| session.kept_agy().is_some() || unsent),
    };
    Some(serde_json::json!({
        "session_id": session.live,
        "profile_id":rusterm.profile.id,
        "auth_source":session.auth_source,
        "tab_id": session.tab_id,
        "workspace": ws.name,
        "workspace_index": ws_idx,
        "index": tab_idx,
        "name": name,
        "session_name": session_name,
        "folder": folder,
        "path": path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "branch": branch,
        "program": program.label(),
        "agy_comes_back": agy_comes_back,
        "status": if session.not_started() { "not_started" } else { status_str(status) },
        "task_summary": task_summary,
        "claude_session_id": claude_session_id,
        "waiting_claude_session_id": session.waiting_claude_session_id,
        "further_waiting_session_ids": session.further_waiting_session_ids,
        "exit": exit_json(exit),
        "active": active,
        "pinned": session.pinned,
        "auto_nudge": session.features.auto_nudge.as_str(),
        "auto_nudge_effective": auto_nudge_effective,
        "auto_nudge_source": auto_nudge_source.as_str(),
        "read_only": session.read_only,
    }))
}

fn resolve_workspace_index(
    rusterm: &Rusterm,
    selector: Option<&serde_json::Value>,
) -> Result<usize, String> {
    let Some(val) = selector.filter(|v| !v.is_null()) else {
        return (rusterm.selected < rusterm.workspaces.len())
            .then_some(rusterm.selected)
            .ok_or_else(|| "no workspace available".to_owned());
    };
    if let Some(idx) = val.as_u64() {
        let idx = usize::try_from(idx).map_err(|_| format!("invalid workspace index: {idx}"))?;
        if idx < rusterm.workspaces.len() {
            return Ok(idx);
        }
        return Err(format!("workspace index {idx} out of range"));
    }
    if let Some(name) = val.as_str() {
        if let Some(pos) = rusterm.workspaces.iter().position(|w| w.name == name) {
            return Ok(pos);
        }
        let key = unique_names::compare_key(name);
        let hits: Vec<usize> = rusterm
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, w)| unique_names::compare_key(&w.name) == key)
            .map(|(i, _)| i)
            .collect();
        if hits.len() == 1 {
            return Ok(hits[0]);
        }
        if let Ok(idx) = name.parse::<usize>() {
            if idx < rusterm.workspaces.len() {
                return Ok(idx);
            }
        }
        return Err(format!("workspace not found: {name:?}"));
    }
    Err("workspace selector must be a name string or 0-based index".to_owned())
}

fn caller_session_workspace_index(rusterm: &Rusterm, params: &serde_json::Value) -> Option<usize> {
    let sid = params
        .get("_caller")
        .and_then(|c| c.get("session_id"))
        .and_then(serde_json::Value::as_u64)?;
    find_session_location(rusterm, sid).map(|(ws_idx, _)| ws_idx)
}

fn require_caller_workspace_index(
    rusterm: &Rusterm,
    params: &serde_json::Value,
    flag: &str,
) -> Result<usize, String> {
    caller_session_workspace_index(rusterm, params).ok_or_else(|| {
        if params.get("_caller").is_some() {
            "calling tab not found; cannot determine its current workspace".to_owned()
        } else {
            format!("missing caller identity for {flag}; cannot determine its current workspace")
        }
    })
}

/// Resolves the target workspace index for a control request.
///
/// `workspace_from_env = true` (set by the CLI/MCP when the workspace came from
/// `RUSTERM_WORKSPACE` rather than an explicit flag) requires `_caller` and
/// resolves to the workspace currently holding that tab so renamed workspaces
/// keep working for running tabs (`#561`). Without `_caller` or when the tab is
/// no longer in this window, fails instead of falling back to the stale name.
fn resolve_request_workspace_index(
    rusterm: &Rusterm,
    params: &serde_json::Value,
) -> Result<usize, String> {
    if params
        .get("workspace_from_env")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return require_caller_workspace_index(rusterm, params, "workspace_from_env");
    }
    resolve_workspace_index(rusterm, params.get("workspace"))
}

/// Resolves `caller_workspace`, preferring the tab's current workspace when
/// `caller_workspace_from_env = true`. Without `_caller` or when the tab is no
/// longer in this window, fails instead of falling back to the stale name.
fn resolve_caller_workspace_name(
    rusterm: &Rusterm,
    params: &serde_json::Value,
) -> Result<Option<String>, String> {
    if params
        .get("caller_workspace_from_env")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        let ws_idx = require_caller_workspace_index(rusterm, params, "caller_workspace_from_env")?;
        return Ok(rusterm.workspaces.get(ws_idx).map(|w| w.name.clone()));
    }
    Ok(params
        .get("caller_workspace")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned))
}

fn find_session_location(rusterm: &Rusterm, session_id: SessionId) -> Option<(usize, usize)> {
    for (ws_idx, ws) in rusterm.workspaces.iter().enumerate() {
        for (tab_idx, session) in ws.sessions.iter().enumerate() {
            if session.live == Some(session_id) {
                return Some((ws_idx, tab_idx));
            }
        }
    }
    None
}

fn required_session_id(params: &serde_json::Value) -> Result<SessionId, String> {
    params
        .get("session_id")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "missing or invalid required parameter 'session_id'".to_owned())
}

pub(crate) fn expand_dir_path(
    raw: &str,
    home: Option<&Path>,
    relative_base: Option<&Path>,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("folder path must not be empty".to_owned());
    }
    let expanded = if trimmed == "~" {
        home.map(Path::to_path_buf)
            .ok_or_else(|| "HOME is not set, cannot expand '~'".to_owned())?
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home.map(|h| h.join(rest.trim_start_matches('/')))
            .ok_or_else(|| "HOME is not set, cannot expand '~/'".to_owned())?
    } else if trimmed.starts_with('/') {
        PathBuf::from(trimmed)
    } else if let Some(base) = relative_base {
        base.join(trimmed)
    } else {
        return Err(format!(
            "expected an absolute path or '~' path: {trimmed:?}"
        ));
    };

    let meta = std::fs::metadata(&expanded)
        .map_err(|err| format!("folder {} is not accessible: {err}", expanded.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", expanded.display()));
    }
    std::fs::canonicalize(&expanded)
        .map_err(|err| format!("cannot resolve {}: {err}", expanded.display()))
}

fn rpc_workspace_list(
    state: ReadSignal<Rusterm>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (workspace_sort, workspaces, caller_workspace, caller_read_only) =
        state.with(|rusterm| {
            let caller_workspace = if params
                .get("workspace_from_env")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                let idx = resolve_request_workspace_index(rusterm, params)?;
                workspace_info_json(rusterm, idx)
            } else {
                None
            };
            let caller_read_only = is_caller_read_only(rusterm, params);
            let workspaces: Vec<serde_json::Value> = (0..rusterm.workspaces.len())
                .filter_map(|i| workspace_info_json(rusterm, i))
                .collect();
            Ok::<_, String>((
                rusterm.workspace_sort.as_str(),
                workspaces,
                caller_workspace,
                caller_read_only,
            ))
        })?;
    let mut out = serde_json::json!({
        "workspace_sort": workspace_sort,
        "workspaces": workspaces,
    });
    if let Some(ws) = caller_workspace {
        out["caller_workspace"] = ws;
    }
    if caller_read_only {
        out["caller_read_only"] = serde_json::json!(true);
    }
    Ok(out)
}

fn requested_layout(
    params: &serde_json::Value,
) -> Result<Option<discover::WorktreeLayout>, String> {
    params
        .get("worktree_layout")
        .map(|v| discover::WorktreeLayout::parse(v.as_str().unwrap_or_default()))
        .transpose()
}

fn rpc_workspace_update(
    shared: Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    rpc_workspace_update_inner(shared, sessions, params, false)
}

fn rpc_workspace_update_inner(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
    auto_name: bool,
) -> Result<serde_json::Value, String> {
    let index = state.with(|rusterm| resolve_request_workspace_index(rusterm, params))?;
    let new_folder = match params.get("folder") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(raw)) => Some(expand_dir_path(raw, sessions.home(), None)?),
        Some(_) => return Err("parameter 'folder' must be a string".to_owned()),
    };
    let new_name = match params.get("name") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(raw)) => Some(raw.as_str()),
        Some(_) => return Err("parameter 'name' must be a string".to_owned()),
    };
    let new_auto_nudge = match params.get("auto_nudge") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(raw)) => Some(FeatureFlag::parse(raw).ok_or_else(|| {
            "parameter 'auto_nudge' must be 'inherit', 'on', or 'off'".to_owned()
        })?),
        Some(_) => return Err("parameter 'auto_nudge' must be a string".to_owned()),
    };
    let layout = requested_layout(params)?;
    if layout.is_none() && new_folder.is_none() && new_name.is_none() && new_auto_nudge.is_none() {
        return Err(
            "workspace.update requires at least one of 'name', 'folder', 'auto_nudge' or 'worktree_layout'"
                .to_owned(),
        );
    }

    let mut result: Result<usize, String> = Ok(index);
    set_state.update(|rusterm| {
        let Some(ws) = rusterm.workspaces.get(index) else {
            result = Err("updated workspace not found".to_owned());
            return;
        };
        let current_name = ws.name.clone();
        let effective_folder = new_folder.clone().or_else(|| ws.folder.clone());
        let validated_name = if let Some(raw_name) = new_name {
            let taken = unique_names::taken_workspaces(
                rusterm,
                rusterm.profile_index,
                Some((rusterm.profile_index, index)),
            );
            if auto_name {
                Some(unique_names::decide_workspace_auto(&taken, raw_name))
            } else if raw_name.trim().is_empty() {
                let derived = discover::default_name(effective_folder.as_deref());
                Some(unique_names::decide_workspace_auto(&taken, &derived))
            } else {
                match unique_names::decide_workspace_given(&taken, raw_name, Some(&current_name)) {
                    Ok(ok) => Some(ok),
                    Err(msg) => {
                        result = Err(msg);
                        return;
                    }
                }
            }
        } else {
            None
        };
        if let Some(value) = layout {
            rusterm.workspaces[index].worktree_layout = value;
        }
        if let Some(flag) = new_auto_nudge {
            if let Some(ws) = rusterm.workspaces.get_mut(index) {
                ws.features.auto_nudge = flag;
            }
        }
        if new_folder.is_some() || validated_name.is_some() {
            if let Some(moved) = rusterm.update_workspace_tracking(
                index,
                new_folder.clone(),
                validated_name.as_deref(),
            ) {
                result = Ok(moved);
            }
        }
    });

    let next_index = result?;
    state
        .with(|rusterm| workspace_info_json(rusterm, next_index))
        .ok_or_else(|| "updated workspace not found".to_owned())
}

fn rpc_workspace_select(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let selector = params
        .get("workspace")
        .filter(|v| !v.is_null())
        .ok_or_else(|| "missing required parameter 'workspace'".to_owned())?;
    let index = state.with(|rusterm| resolve_workspace_index(rusterm, Some(selector)))?;
    let ui = Some(Rc::clone(sessions));
    let mut final_index = index;
    show(set_state, &ui, |rusterm| {
        rusterm.select_workspace(index);
        final_index = rusterm.selected;
    });
    let shown = state.with(Rusterm::shown_live);
    sessions.show(shown);
    state
        .with(|rusterm| workspace_info_json(rusterm, final_index))
        .ok_or_else(|| "selected workspace not found".to_owned())
}

fn parse_sort_order_param(params: &serde_json::Value) -> Result<SortOrder, String> {
    let raw = params
        .get("order")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing required string parameter 'order'".to_owned())?;
    SortOrder::parse(raw).ok_or_else(|| {
        format!("invalid sort order {raw:?}; expected one of: manual, status, name, recent")
    })
}

fn parse_move_spec(params: &serde_json::Value) -> Result<(Option<isize>, Option<usize>), String> {
    let delta = match params.get("delta") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| "'delta' must be an integer".to_owned())?;
            let n = isize::try_from(n).map_err(|_| format!("invalid 'delta': {n}"))?;
            Some(n)
        }
    };
    let index = match params.get("index") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "'index' must be a non-negative integer".to_owned())?;
            let n = usize::try_from(n).map_err(|_| format!("invalid 'index': {n}"))?;
            Some(n)
        }
    };
    match (delta, index) {
        (Some(_), Some(_)) => Err("specify either 'delta' or 'index', not both".to_owned()),
        (None, None) => Err("missing required parameter 'delta' or 'index'".to_owned()),
        other => Ok(other),
    }
}

fn rpc_workspace_pin(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let requested = match params.get("pinned") {
        None | Some(serde_json::Value::Null) => None,
        Some(val) => match val.as_bool() {
            Some(b) => Some(b),
            None => return Err("'pinned' must be a boolean".to_owned()),
        },
    };
    let (index, current_pinned) = state.with(|rusterm| {
        let idx = resolve_workspace_index(rusterm, params.get("workspace"))?;
        Ok::<_, String>((idx, rusterm.workspaces[idx].pinned))
    })?;
    let target_pinned = requested.unwrap_or(!current_pinned);
    let mut next_index = index;
    set_state.update(|rusterm| {
        if let Some(moved) = rusterm.set_workspace_pinned(index, target_pinned) {
            next_index = moved;
        }
    });
    let shown = state.with(Rusterm::shown_live);
    sessions.show(shown);
    state
        .with(|rusterm| workspace_info_json(rusterm, next_index))
        .ok_or_else(|| "workspace not found".to_owned())
}

fn rpc_workspace_move(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (delta_arg, index_arg) = parse_move_spec(params)?;
    let (ws_idx, delta) = state.with(|rusterm| {
        let idx = resolve_workspace_index(rusterm, params.get("workspace"))?;
        let pinned_count = rusterm.pinned_workspace_count();
        let len = rusterm.workspaces.len();
        let is_pinned = rusterm.workspaces[idx].pinned;
        let delta = match (delta_arg, index_arg) {
            (Some(d), None) => d,
            (None, Some(target)) => {
                if target >= len {
                    return Err(format!("target index {target} out of range"));
                }
                if is_pinned && target >= pinned_count {
                    return Err(
                        "cannot move pinned workspace into unpinned zone; unpin it first"
                            .to_owned(),
                    );
                }
                if !is_pinned && target < pinned_count {
                    return Err(
                        "cannot move unpinned workspace into pinned zone; pin it first".to_owned(),
                    );
                }
                target as isize - idx as isize
            }
            _ => unreachable!(),
        };
        Ok::<_, String>((idx, delta))
    })?;

    let mut moved = false;
    let mut final_idx = ws_idx;
    set_state.update(|rusterm| {
        if rusterm.move_workspace(ws_idx, delta) {
            moved = true;
            final_idx = ws_idx.checked_add_signed(delta).unwrap_or(ws_idx);
        }
    });
    let shown = state.with(Rusterm::shown_live);
    sessions.show(shown);
    let mut info = state
        .with(|rusterm| workspace_info_json(rusterm, final_idx))
        .ok_or_else(|| "workspace not found".to_owned())?;
    let ws_sort = state.with(|rusterm| rusterm.workspace_sort.as_str());
    if let Some(obj) = info.as_object_mut() {
        obj.insert("moved".to_owned(), serde_json::json!(moved));
        obj.insert("workspace_sort".to_owned(), serde_json::json!(ws_sort));
    }
    Ok(info)
}

fn rpc_workspace_sort(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let order = parse_sort_order_param(params)?;
    set_state.update(|rusterm| {
        rusterm.set_workspace_sort(order);
    });
    let shown = state.with(Rusterm::shown_live);
    sessions.show(shown);
    let workspaces: Vec<serde_json::Value> = state.with(|rusterm| {
        (0..rusterm.workspaces.len())
            .filter_map(|i| workspace_info_json(rusterm, i))
            .collect()
    });
    Ok(serde_json::json!({
        "order": order.as_str(),
        "workspace_sort": order.as_str(),
        "workspaces": workspaces,
    }))
}

fn rpc_workspace_discover(
    state: ReadSignal<Rusterm>,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<Reply, String> {
    let (ws_index, ws_name, root, open_paths) = state.with(|rusterm| {
        let idx = resolve_request_workspace_index(rusterm, params)?;
        let ws = &rusterm.workspaces[idx];
        let root = ws
            .folder
            .clone()
            .or_else(|| sessions.home().map(Path::to_path_buf))
            .ok_or_else(|| format!("workspace {:?} has no folder", ws.name))?;
        let open_paths = open_paths(ws, Some(sessions));
        Ok::<_, String>((idx, ws.name.clone(), root, open_paths))
    })?;

    Ok(Reply::Later(Box::new(move |_| {
        let open_paths: Vec<_> = open_paths
            .into_iter()
            .map(|(id, path)| (id, canonical_or_self(&path)))
            .collect();
        let mut discovery = discover::discover_workspace(&root);
        enrich_discovery(&mut discovery, &open_paths);
        Ok(serde_json::json!({
            "workspace": ws_name,
            "index": ws_index,
            "kind": discovery.kind,
            "root": discovery.root,
            "worktrees": discovery.worktrees,
            "repos": discovery.repos,
        }))
    })))
}

/// A tab with a folder: its number, or the id of a saved Claude tab that has
/// not started. The folder is as the tab says it: to resolve it asks the disk.
type OpenPath = (Result<SessionId, String>, PathBuf);

fn open_paths(ws: &Workspace, sessions: Option<&Sessions>) -> Vec<OpenPath> {
    let tab = |s: &Session| {
        let live = s.live.and_then(|id| sessions?.live(id));
        let path = live.map(|live| live.folder()).or_else(|| s.path.clone())?;
        let id = match s.live {
            Some(id) => Ok(id),
            None if s.has_conversation() => Err(s.tab_id.clone()),
            None => return None,
        };
        Some((id, path))
    };
    ws.sessions.iter().filter_map(tab).collect()
}

/// The numbers and the ids of the tabs in the folders that `is_in` takes.
fn tabs_in(all: &[OpenPath], is_in: impl Fn(&PathBuf) -> bool) -> (Vec<SessionId>, Vec<String>) {
    let (mut numbers, mut ids) = (Vec::new(), Vec::new());
    for (id, _) in all.iter().filter(|(_, path)| is_in(path)) {
        match id {
            Ok(number) => numbers.push(*number),
            Err(id) => ids.push(id.clone()),
        }
    }
    (numbers, ids)
}

fn enrich_discovery(discovery: &mut discover::Discovery, open_paths: &[OpenPath]) {
    for wt in &mut discovery.worktrees {
        let folder = canonical_or_self(&wt.path);
        (wt.open_session_ids, wt.not_started_tab_ids) =
            tabs_in(open_paths, |path| path.starts_with(&folder));
    }
    for repo in &mut discovery.repos {
        let folder = canonical_or_self(&repo.path);
        (repo.open_session_ids, repo.not_started_tab_ids) =
            tabs_in(open_paths, |path| path.starts_with(&folder));
    }
}

fn rpc_tab_list(
    state: ReadSignal<Rusterm>,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let ws_filter = params.get("workspace").filter(|v| !v.is_null());
    let tabs = state.with(|rusterm| {
        let indices: Vec<usize> = if let Some(sel) = ws_filter {
            vec![resolve_workspace_index(rusterm, Some(sel))?]
        } else {
            (0..rusterm.workspaces.len()).collect()
        };
        let mut out = Vec::new();
        for ws_idx in indices {
            let tab_count = rusterm.workspaces[ws_idx].sessions.len();
            for tab_idx in 0..tab_count {
                if let Some(info) = tab_info_json(rusterm, sessions, ws_idx, tab_idx) {
                    out.push(info);
                }
            }
        }
        Ok::<_, String>(out)
    })?;
    Ok(serde_json::json!({ "tabs": tabs }))
}

fn rpc_tab_focus(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (ws_idx, tab_idx, tab_id) = located_tab(state, sessions, params)?;
    let ui = Some(Rc::clone(sessions));
    show(set_state, &ui, |rusterm| {
        let seq = rusterm.next_activity_seq();
        rusterm.selected = ws_idx;
        if let Some(ws) = rusterm.workspaces.get_mut(ws_idx) {
            ws.selected = tab_idx;
            ws.last_active_seq = seq;
            if let Some(s) = ws.sessions.get_mut(tab_idx) {
                s.last_active_seq = seq;
            }
            ws.apply_tab_sort();
        }
        rusterm.apply_workspace_sort();
    });
    sessions.show(state.with(Rusterm::shown_live));
    tab_json(state, sessions, &tab_id)
}

fn rpc_tab_move(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (ws_idx, tab_idx, tab_id) = located_tab(state, sessions, params)?;
    let (delta_arg, index_arg) = parse_move_spec(params)?;
    let (delta, was_selected_ws) = state.with(|rusterm| {
        let ws = &rusterm.workspaces[ws_idx];
        let pinned_count = ws.pinned_count();
        let len = ws.sessions.len();
        let is_pinned = ws.sessions[tab_idx].pinned;
        let delta = match (delta_arg, index_arg) {
            (Some(d), None) => d,
            (None, Some(target)) => {
                if target >= len {
                    return Err(format!("target index {target} out of range"));
                }
                if is_pinned && target >= pinned_count {
                    return Err(
                        "cannot move pinned tab into unpinned zone; unpin it first".to_owned()
                    );
                }
                if !is_pinned && target < pinned_count {
                    return Err(
                        "cannot move unpinned tab into pinned zone; pin it first".to_owned()
                    );
                }
                target as isize - tab_idx as isize
            }
            _ => unreachable!(),
        };
        Ok::<_, String>((delta, rusterm.selected == ws_idx))
    })?;

    let mut moved = false;
    if was_selected_ws {
        let ui = Some(Rc::clone(sessions));
        show(set_state, &ui, |rusterm| {
            moved = rusterm.move_session(ws_idx, tab_idx, delta);
        });
    } else {
        set_state.update(|rusterm| {
            moved = rusterm.move_session(ws_idx, tab_idx, delta);
        });
    }

    let (mut info, tab_sort) = state
        .with(|rusterm| {
            let (ws_idx, tab_idx) = find_tab(rusterm, &tab_id)?;
            let info = tab_info_json(rusterm, sessions, ws_idx, tab_idx)?;
            let sort = rusterm.workspaces[ws_idx].tab_sort.as_str();
            Some((info, sort))
        })
        .ok_or_else(|| format!("no tab with id {tab_id}"))?;
    if let Some(obj) = info.as_object_mut() {
        obj.insert("moved".to_owned(), serde_json::json!(moved));
        obj.insert("tab_sort".to_owned(), serde_json::json!(tab_sort));
    }
    Ok(info)
}

fn rpc_tab_sort(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let order = parse_sort_order_param(params)?;
    let (ws_idx, was_selected_ws) = state.with(|rusterm| {
        let idx = resolve_request_workspace_index(rusterm, params)?;
        Ok::<_, String>((idx, rusterm.selected == idx))
    })?;
    if was_selected_ws {
        let ui = Some(Rc::clone(sessions));
        show(set_state, &ui, |rusterm| {
            rusterm.set_tab_sort(ws_idx, order);
        });
    } else {
        set_state.update(|rusterm| {
            rusterm.set_tab_sort(ws_idx, order);
        });
    }
    let (ws_name, tabs) = state.with(|rusterm| {
        let ws = &rusterm.workspaces[ws_idx];
        let tabs: Vec<serde_json::Value> = (0..ws.sessions.len())
            .filter_map(|tab_idx| tab_info_json(rusterm, sessions, ws_idx, tab_idx))
            .collect();
        (ws.name.clone(), tabs)
    });
    Ok(serde_json::json!({
        "workspace": ws_name,
        "workspace_index": ws_idx,
        "order": order.as_str(),
        "tab_sort": order.as_str(),
        "tabs": tabs,
    }))
}

fn rpc_tab_pin(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (ws_idx, tab_idx, tab_id) = located_tab(state, sessions, params)?;
    let requested = match params.get("pinned") {
        None | Some(serde_json::Value::Null) => None,
        Some(val) => match val.as_bool() {
            Some(b) => Some(b),
            None => return Err("'pinned' must be a boolean".to_owned()),
        },
    };
    let (current_pinned, was_selected_ws) = state.with(|rusterm| {
        let pinned = rusterm.workspaces[ws_idx].sessions[tab_idx].pinned;
        (pinned, rusterm.selected == ws_idx)
    });
    let target_pinned = requested.unwrap_or(!current_pinned);

    if was_selected_ws {
        let ui = Some(Rc::clone(sessions));
        show(set_state, &ui, |rusterm| {
            rusterm.set_session_pinned(ws_idx, tab_idx, target_pinned);
        });
    } else {
        set_state.update(|rusterm| {
            rusterm.set_session_pinned(ws_idx, tab_idx, target_pinned);
        });
    }
    tab_json(state, sessions, &tab_id)
}

/// Names a pane. Nothing is typed into what runs in it.
fn rpc_tab_rename(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let name = params
        .get("session_name")
        .and_then(serde_json::Value::as_str)
        .ok_or("missing required parameter 'session_name'")?;
    let name = pane_name::checked(name)?;
    let (ws_idx, tab_idx, tab_id) = located_tab(state, sessions, params)?;
    set_state.update(|rusterm| rusterm.name_pane_at(ws_idx, tab_idx, &name));
    tab_json(state, sessions, &tab_id)
}

fn rpc_tab_close(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
    call: &control::Call,
) -> Result<Reply, String> {
    let (ws_idx, tab_idx, _) = located_tab(state, sessions, params)?;
    let force = match params.get("force") {
        None | Some(serde_json::Value::Null) => false,
        Some(val) => val
            .as_bool()
            .ok_or_else(|| "'force' must be a boolean".to_owned())?,
    };
    sessions.reap_expired_parked(Instant::now());
    let (ws_name, ws_folder, was_selected_ws, tab) = state.with(|rusterm| {
        let ws = &rusterm.workspaces[ws_idx];
        let shown = rusterm.selected == ws_idx;
        (
            ws.name.clone(),
            ws.folder.clone(),
            shown,
            ws.sessions[tab_idx].clone(),
        )
    });
    let live = tab.live;
    if tab.pinned {
        let named = match live {
            Some(id) => format!("session {id}"),
            None => format!("tab '{}'", tab.display_name()),
        };
        return Err(format!("{named} is pinned; unpin it first"));
    }

    let mut closed = None;
    let mut empty = false;
    set_state.update(|rusterm| {
        if let Some(ws) = rusterm.workspaces.get_mut(ws_idx) {
            if tab_idx < ws.sessions.len() {
                closed = Some(ws.sessions.remove(tab_idx));
                if tab_idx < ws.selected {
                    ws.selected -= 1;
                }
                ws.selected = ws.selected.min(ws.sessions.len().saturating_sub(1));
                empty = ws.sessions.is_empty();
            }
        }
    });
    let mut parked = false;
    if let Some(mut session) = closed {
        if let Some(session_id) = live {
            ask::window::on_tab_closed((state, set_state), sessions, session_id);
        }
        sessions.drop_kept(&session.tab_id, None);
        if let Some(session_id) = live {
            tty::cancel_children((state, set_state), sessions, session_id);
            set_state.update(|h| snapshot_live_session(h, &mut session, sessions));
            // Its number stays, see `close_tab`.
            if force || session.exit.is_some() {
                sessions.hard_close(session_id);
            } else {
                parked = sessions.park(session_id);
            }
        }
        let mut evicted = None;
        set_state.update(|rusterm| {
            evicted = rusterm.push_closed_tab(ClosedTab {
                workspace_name: ws_name.clone(),
                workspace_folder: ws_folder.clone(),
                tab_index: tab_idx,
                session,
                closed_at: Instant::now(),
            });
        });
        if let Some(evicted_id) = evicted {
            sessions.hard_close(evicted_id);
        }
    } else if let Some(session_id) = live {
        sessions.hard_close(session_id);
    }

    // The last tab gets a new one in its place at once. Its shell starts as
    // that of a saved tab does, and the window does not wait for it.
    let replacement = empty.then(|| {
        let folder = ws_folder.as_deref();
        let shown = folder.map_or_else(|| "~".to_owned(), |path| sessions.shown_folder(path));
        let mut session = Session::new(&shown, None, Program::Shell, Status::Idle);
        session.path = ws_folder.clone();
        session.auth_source = state.with(|h| h.profile.binding()).auth_source;
        session
    });
    let new_tab = replacement.as_ref().map(|tab| tab.tab_id.clone());
    let ui = Some(Rc::clone(sessions));
    if was_selected_ws {
        show(set_state, &ui, |rusterm| {
            if let (Some(ws), Some(session)) = (rusterm.workspaces.get_mut(ws_idx), replacement) {
                ws.sessions.push(session);
                ws.selected = ws.sessions.len() - 1;
            }
        });
        let shown = state.with(Rusterm::shown_live);
        sessions.show(shown);
    } else {
        let mut shown = None;
        set_state.update(|rusterm| {
            if let (Some(ws), Some(session)) = (rusterm.workspaces.get_mut(ws_idx), replacement) {
                ws.sessions.push(session);
                ws.selected = ws.sessions.len() - 1;
            }
            shown = rusterm.shown_live();
        });
        sessions.show(shown);
    }

    let answer = serde_json::json!({
        "closed": true,
        "session_id": live,
        "tab_id": tab.tab_id,
        "name": tab.display_name(),
        "forced": force,
        "parked": parked,
    });
    let Some(new_tab) = new_tab else {
        return Ok(Reply::Now(answer));
    };
    set_state.update(|h| h.start_tab(&new_tab, None, sessions));
    let waits = state.with(|h| {
        let mut tabs = h.workspaces.iter().flat_map(|w| &w.sessions);
        tabs.any(|tab| tab.tab_id == new_tab && tab.live.is_none())
    });
    if !waits {
        return Ok(Reply::Now(answer));
    }
    call.exists(
        "the tab is closed; the shell of the new tab is still starting, and that tab stays",
    );
    Ok(Reply::WithShell(
        new_tab,
        Box::new(move |_, _, _| Ok(Reply::Now(answer))),
    ))
}

fn rpc_tab_closed(
    state: ReadSignal<Rusterm>,
    sessions: &Rc<Sessions>,
) -> Result<serde_json::Value, String> {
    let now = Instant::now();
    sessions.reap_expired_parked(now);
    let closed: Vec<serde_json::Value> = state.with(|rusterm| {
        rusterm
            .closed_tabs
            .iter()
            .rev()
            .enumerate()
            .map(|(index, entry)| {
                let live = entry.session.live.is_some_and(|id| sessions.is_parked(id));
                let seconds_ago = now.saturating_duration_since(entry.closed_at).as_secs();
                serde_json::json!({
                    "index": index,
                    "workspace": entry.workspace_name,
                    "profile_id":rusterm.profile.id,
                    "auth_source":entry.session.auth_source,
                    "folder": entry.session.folder,
                    "path": entry.session.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    "session_name": entry.session.session_name,
                    "claude_session_id": entry.session.claude_session_id,
                    "waiting_claude_session_id": entry.session.waiting_claude_session_id,
                    "further_waiting_session_ids": entry.session.further_waiting_session_ids,
                    "live": live,
                    "seconds_ago": seconds_ago,
                })
            })
            .collect()
    });
    Ok(serde_json::json!({ "closed": closed }))
}

fn not_started(tab: &Session) -> String {
    has_not_started(tab.display_name())
}

fn has_not_started(name: &str) -> String {
    format!("tab '{name}' has not started")
}

impl Target {
    fn of(ws: &Workspace, tab: &Session) -> Self {
        Self {
            id: tab.live,
            tab_id: tab.tab_id.clone(),
            name: tab.display_name().to_owned(),
            workspace: ws.name.clone(),
        }
    }
}

/// The tab that a text is for, also one without a terminal.
fn text_target(
    state: ReadSignal<Rusterm>,
    sessions: &Sessions,
    params: &serde_json::Value,
) -> Result<Target, String> {
    let to = state.with(|h| match locate(h, params) {
        Ok((ws_idx, tab_idx, _)) => {
            let ws = &h.workspaces[ws_idx];
            Ok(Target::of(ws, &ws.sessions[tab_idx]))
        }
        Err(error) => h.reopening_target(params).ok_or(error),
    })?;
    if let Some(id) = to.id {
        sessions.check_control_access(id)?;
    }
    Ok(to)
}

/// The tab that `params` name, by its number, its id or its name, and its
/// number. A tab that has not started has none.
fn locate(
    rusterm: &Rusterm,
    params: &serde_json::Value,
) -> Result<(usize, usize, Option<SessionId>), String> {
    let caller_ws = resolve_caller_workspace_name(rusterm, params)?;
    let numbered = |id| {
        let (ws_idx, tab_idx) =
            find_session_location(rusterm, id).ok_or_else(|| format!("session {id} not found"))?;
        Ok((ws_idx, tab_idx, Some(id)))
    };
    let by_id = |raw: &str| {
        let (ws_idx, tab_idx) = find_tab(rusterm, &tab_id::normalized(raw)?)?;
        let live = rusterm.workspaces[ws_idx].sessions[tab_idx].live;
        Some((ws_idx, tab_idx, live))
    };
    match params.get("session_id") {
        Some(serde_json::Value::String(raw)) => {
            return by_id(raw.trim()).ok_or_else(|| format!("no tab with id {}", raw.trim()));
        }
        Some(raw) if raw.is_u64() => return numbered(required_session_id(params)?),
        _ => {}
    }
    let Some(target) = params
        .get("target")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return numbered(required_session_id(params)?);
    };
    if let Ok(id) = target.parse::<u64>() {
        return numbered(id);
    }
    if let Some(found) = by_id(target) {
        return Ok(found);
    }
    let (ws_filter, tab_name) = match target.split_once(':') {
        Some((ws, tab)) => (Some(ws.to_owned()), tab),
        None => (caller_ws, target),
    };
    let filter_key = ws_filter.as_deref().map(unique_names::compare_key);
    let mut matches: Vec<(usize, usize, Option<SessionId>, String)> = Vec::new();
    for (ws_idx, ws) in rusterm.workspaces.iter().enumerate() {
        let in_scope = match (&ws_filter, &filter_key) {
            (Some(filter), Some(fkey)) => {
                ws.name == *filter || unique_names::compare_key(&ws.name) == *fkey
            }
            _ => true,
        };
        for (tab_idx, tab) in ws.sessions.iter().enumerate() {
            // A whole name finds its pane in any workspace.
            if tab.session_name.as_deref() == Some(target)
                || in_scope && (tab.name() == tab_name || tab.display_name() == tab_name)
            {
                let name = format!("{}:{}", ws.name, tab.display_name());
                let named = match tab.live {
                    Some(id) => format!("{name} (#{id})"),
                    None => format!("{name} ({})", tab.tab_id),
                };
                matches.push((ws_idx, tab_idx, tab.live, named));
            }
        }
    }
    match matches.len() {
        0 => Err(format!("target '{target}' not found")),
        1 => Ok((matches[0].0, matches[0].1, matches[0].2)),
        _ => {
            let list: Vec<&str> = matches.iter().map(|m| m.3.as_str()).collect();
            Err(format!(
                "ambiguous_target: '{target}' matched {}",
                list.join(", ")
            ))
        }
    }
}

/// As [`locate`], for what needs a running tab.
fn resolve_target_session(
    rusterm: &Rusterm,
    params: &serde_json::Value,
) -> Result<(usize, usize, SessionId), String> {
    let (ws_idx, tab_idx, live) = locate(rusterm, params)?;
    let id = live.ok_or_else(|| not_started(&rusterm.workspaces[ws_idx].sessions[tab_idx]))?;
    Ok((ws_idx, tab_idx, id))
}

/// The tab that a method moves or changes. Its id stays while its place does
/// not, and a TTY tab is left alone.
fn located_tab(
    state: ReadSignal<Rusterm>,
    sessions: &Sessions,
    params: &serde_json::Value,
) -> Result<(usize, usize, String), String> {
    let (ws_idx, tab_idx, live) = state.with(|rusterm| locate(rusterm, params))?;
    if let Some(id) = live {
        sessions.check_control_access(id)?;
    }
    let tab_id = state.with(|h| h.workspaces[ws_idx].sessions[tab_idx].tab_id.clone());
    Ok((ws_idx, tab_idx, tab_id))
}

fn tab_json(
    state: ReadSignal<Rusterm>,
    sessions: &Rc<Sessions>,
    tab_id: &str,
) -> Result<serde_json::Value, String> {
    state
        .with(|rusterm| {
            let (ws_idx, tab_idx) = find_tab(rusterm, tab_id)?;
            tab_info_json(rusterm, sessions, ws_idx, tab_idx)
        })
        .ok_or_else(|| format!("no tab with id {tab_id}"))
}

fn rpc_config_auto_nudge(
    (state, set_state): Shared,
    _sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let updated = match params.get("enabled") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Bool(b)) => Some(*b),
        Some(serde_json::Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "on" | "true" => Some(true),
            "off" | "false" => Some(false),
            _ => return Err("parameter 'enabled' must be 'on' or 'off'".to_owned()),
        },
        Some(_) => return Err("parameter 'enabled' must be 'on' or 'off'".to_owned()),
    };
    if let Some(enabled) = updated {
        set_state.update(|rusterm| {
            rusterm.features.auto_nudge = enabled;
        });
    }
    let current = state.with(|rusterm| rusterm.features.auto_nudge);
    Ok(serde_json::json!({ "auto_nudge": current }))
}

fn rpc_tab_auto_nudge(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let raw_mode = params
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing required parameter 'mode' ('inherit' | 'on' | 'off')".to_owned())?;
    let flag = FeatureFlag::parse(raw_mode)
        .ok_or_else(|| "parameter 'mode' must be 'inherit', 'on', or 'off'".to_owned())?;
    let (ws_idx, tab_idx, tab_id) = located_tab(state, sessions, params)?;
    let session_id = state.with(|h| h.workspaces[ws_idx].sessions[tab_idx].live);
    set_state.update(|rusterm| {
        if let Some(session) = rusterm
            .workspaces
            .get_mut(ws_idx)
            .and_then(|ws| ws.sessions.get_mut(tab_idx))
        {
            session.features.auto_nudge = flag;
        }
    });
    let (effective, source) = state.with(|rusterm| rusterm.resolve_auto_nudge(ws_idx, tab_idx));
    Ok(serde_json::json!({
        "session_id": session_id,
        "tab_id": tab_id,
        "auto_nudge": flag.as_str(),
        "auto_nudge_effective": effective,
        "auto_nudge_source": source.as_str(),
    }))
}

#[derive(Clone, Debug)]
struct MsgRecord {
    profile_id: String,
    id: u64,
    from_session_id: Option<SessionId>,
    from_tab_id: Option<String>,
    from_label: String,
    tab_id: String,
    /// `None`: the tab had no number yet.
    to_session_id: Option<SessionId>,
    to_name: Option<String>,
    workspace: String,
    message: String,
    status: String,
    /// Why it was not delivered.
    reason: Option<String>,
    /// Whether the delivery outcome was unknown (`outcome: "unknown"`).
    outcome_unknown: bool,
    /// When the message was sent, in Unix milliseconds.
    sent_at_ms: u64,
}

struct HubWatcher {
    id: u64,
    wake: Arc<dyn Fn() + Send + Sync>,
}

pub(crate) struct HubWatchGuard(u64);

impl Drop for HubWatchGuard {
    fn drop(&mut self) {
        if let Ok(mut hub) = msg_hub().lock() {
            hub.watchers.retain(|w| w.id != self.0);
        }
    }
}

#[derive(Default)]
struct MessageHub {
    next_id: u64,
    next_watcher_id: u64,
    history: std::collections::VecDeque<MsgRecord>,
    watchers: Vec<HubWatcher>,
}

static MSG_HUB: std::sync::OnceLock<std::sync::Mutex<MessageHub>> = std::sync::OnceLock::new();

fn msg_hub() -> &'static std::sync::Mutex<MessageHub> {
    MSG_HUB.get_or_init(|| std::sync::Mutex::new(MessageHub::default()))
}

pub(crate) fn watch_msg_hub(wake: Arc<dyn Fn() + Send + Sync>) -> HubWatchGuard {
    let mut hub = msg_hub().lock().unwrap_or_else(|e| e.into_inner());
    hub.next_watcher_id += 1;
    let id = hub.next_watcher_id;
    hub.watchers.push(HubWatcher { id, wake });
    HubWatchGuard(id)
}

fn notify_msg_hub_watchers(wakes: Vec<Arc<dyn Fn() + Send + Sync>>) {
    for wake in wakes {
        wake();
    }
}

fn take_watchers(hub: &MessageHub) -> Vec<Arc<dyn Fn() + Send + Sync>> {
    hub.watchers.iter().map(|w| Arc::clone(&w.wake)).collect()
}

/// Resolves the current displayable `session_name` of `session_id` within the
/// current profile, matching what `tab_info_json` (`tab list`) reports.
fn sender_tab_name(
    rusterm: &Rusterm,
    sessions: &Sessions,
    session_id: SessionId,
) -> Option<String> {
    let (ws_idx, tab_idx) = find_session_location(rusterm, session_id)?;
    let session = rusterm.workspaces.get(ws_idx)?.sessions.get(tab_idx)?;
    let raw = if let Some(live) = session
        .live
        .filter(|_| session.tty_parent.is_none())
        .and_then(|id| sessions.live(id))
    {
        let live_exit = live.exit();
        let report = live.status();
        let detected_claude = live.claude_session();
        resolved_claude(
            session,
            live_exit.is_some(),
            report
                .as_ref()
                .map(|r| r.app.as_deref() == Some("claude-code")),
            detected_claude.as_ref(),
        )
        .name
    } else {
        session.session_name.clone()
    };
    raw.as_deref()
        .map(crate::start_claude::clean)
        .and_then(|cleaned| {
            let trimmed = cleaned.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
}

fn rpc_msg_send(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
    call: &control::Call,
) -> Result<Reply, String> {
    let to = params
        .get("to")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required parameter 'to'".to_owned())?;
    let message = params
        .get("message")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing required parameter 'message'".to_owned())?
        .to_owned();
    let from_session_id = params
        .get("from_session_id")
        .and_then(serde_json::Value::as_u64);
    let explicit_label = params
        .get("from_label")
        .and_then(serde_json::Value::as_str)
        .and_then(pane_name::clean_sender_label);
    let from_label = explicit_label
        .or_else(|| {
            let sid = from_session_id?;
            state.with(|rusterm| sender_tab_name(rusterm, sessions, sid))
        })
        .unwrap_or_else(|| crate::names::CLI.to_owned());
    let caller_ws = state.with(|rusterm| resolve_caller_workspace_name(rusterm, params))?;

    let mut skipped = 0;
    let targets: Vec<Target> = if to == "@all" {
        state.with(|rusterm| {
            let ws = caller_ws
                .as_deref()
                .and_then(|name| {
                    rusterm
                        .workspaces
                        .iter()
                        .find(|w| w.name == name)
                        .or_else(|| {
                            let key = unique_names::compare_key(name);
                            let mut hits = rusterm
                                .workspaces
                                .iter()
                                .filter(|w| unique_names::compare_key(&w.name) == key);
                            let first = hits.next()?;
                            hits.next().is_none().then_some(first)
                        })
                })
                .or_else(|| rusterm.current());
            let Some(ws) = ws else {
                return Vec::new();
            };
            let cold = |s: &&Session| s.not_started();
            skipped = ws.sessions.iter().filter(cold).count();
            ws.sessions
                .iter()
                .filter(|s| match s.live {
                    Some(id) => from_session_id != Some(id) && s.tty_parent.is_none(),
                    // Its Claude is on the way.
                    None => !s.not_started() && rusterm.text_must_wait(&s.tab_id),
                })
                .map(|s| Target::of(ws, s))
                .collect()
        })
    } else {
        let lookup = serde_json::json!({
            "target": to,
            "caller_workspace": caller_ws,
        });
        vec![text_target(state, sessions, &lookup)?]
    };

    let formatted = msg_queue::format_message(&from_label, from_session_id, &message);
    let profile_id = state.with(|rusterm| rusterm.profile.id.clone());
    let from_tab_id = state.with(|rusterm| {
        let sid = from_session_id?;
        let (ws_idx, tab_idx) = find_session_location(rusterm, sid)?;
        Some(
            rusterm
                .workspaces
                .get(ws_idx)?
                .sessions
                .get(tab_idx)?
                .tab_id
                .clone(),
        )
    });
    let sent_at_ms = msg_queue::now_ms();
    let record_label = from_label.clone();
    let record_message = message.clone();
    let record = move |to: &Target, answer: &serde_json::Value| MsgRecord {
        profile_id: profile_id.clone(),
        id: 0,
        from_session_id,
        from_tab_id: from_tab_id.clone(),
        from_label: record_label.clone(),
        tab_id: to.tab_id.clone(),
        to_session_id: to.id,
        to_name: (!to.name.is_empty()).then(|| to.name.clone()),
        workspace: to.workspace.clone(),
        message: record_message.clone(),
        status: answer["status"].as_str().unwrap_or("failed").to_owned(),
        reason: answer["reason"].as_str().map(str::to_owned),
        outcome_unknown: answer.get("outcome").and_then(serde_json::Value::as_str)
            == Some("unknown"),
        sent_at_ms,
    };
    let fate = |to: Target| (state.with(|h| h.text_for(&to.tab_id, sessions)), to);
    let (waiting, targets): (Vec<_>, Vec<_>) = targets
        .into_iter()
        .map(fate)
        .partition(|(fate, _)| *fate == TextFor::Waits);
    if let [(TextFor::Goes, Target { id: None, name, .. })] = &targets[..] {
        return Err(has_not_started(name));
    }
    if !waiting.is_empty() && !call.begin() {
        return Err("the sender did not wait; nothing was typed".to_owned());
    }
    let mut held_for = Vec::new();
    let mut direct_waiters = Vec::new();
    for (_, to) in waiting {
        let mut answer = serde_json::json!({ "status": "starting" });
        let id = keep_message(record(&to, &answer));
        let held = Held {
            text: formatted.clone(),
            enter: true,
            paste: false,
            target: None,
            history: History::Has(id),
        };
        set_state.update(|h| h.hold_text(&to.tab_id, held, sessions));
        answer["id"] = id.into();
        answer["session_id"] = to.id.into();
        answer["tab_id"] = to.tab_id.into();
        answer["name"] = to.name.into();
        answer["workspace"] = to.workspace.into();
        held_for.push(answer);
    }
    let mut immediate = Vec::new();
    for (fate, to) in targets {
        let queue_meta = if fate == TextFor::Goes {
            state.with(|h| {
                let place = h.place_of(&to.tab_id)?;
                let tab = h.tab_at(place);
                h.msg_queue
                    .should_queue(&to.tab_id, tab.program, tab.reported, tab.status)
                    .then_some((
                        tab.program,
                        tab.live,
                        tab.status,
                        h.msg_queue.can_deliver_immediately(&to.tab_id, tab.status),
                    ))
            })
        } else {
            None
        };
        if let Some((program, live_id, tab_status, deliver_now)) = queue_meta {
            // Review item #4: a gone/timed-out sender must not enqueue and retry.
            if !call.begin() {
                return Err("the sender did not wait; nothing was typed".to_owned());
            }
            if message.len() > msg_queue::MAX_MESSAGE_BYTES {
                let err = msg_queue::EnqueueError::TooLarge.message();
                let mut answer = serde_json::json!({ "status": "failed", "reason": err });
                let id = keep_message(record(&to, &answer));
                answer["id"] = id.into();
                answer["session_id"] = to.id.into();
                answer["tab_id"] = to.tab_id.into();
                answer["name"] = to.name.into();
                answer["workspace"] = to.workspace.into();
                held_for.push(answer);
                continue;
            }
            let queued_profile = state.with(|h| h.profile.id.clone());
            let mut answer = serde_json::json!({ "status": "queued" });
            if !deliver_now {
                let reason = state.with(|h| h.msg_queue.queued_reason(&to.tab_id, tab_status));
                answer["reason"] = reason.into();
            }
            let id = keep_message(record(&to, &answer));
            let (direct_tx, direct_rx) = if deliver_now {
                let (tx, rx) = msg_queue::DirectReplyHandle::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let queued = msg_queue::QueuedMsg {
                id,
                profile_id: queued_profile,
                tab_id: to.tab_id.clone(),
                workspace: to.workspace.clone(),
                from_session_id,
                from_label: from_label.clone(),
                raw_message: message.clone(),
                formatted: formatted.clone(),
                expected_program: program.into(),
                expected_live: live_id,
                queued_at_ms: sent_at_ms,
                direct_reply: direct_tx,
            };
            let mut enq = Ok(());
            set_state.update(|h| {
                enq = h.msg_queue.enqueue(queued);
            });
            if let Err(err) = enq {
                settle_message_status(id, to.id, "failed", Some(err.message()));
                answer["status"] = "failed".into();
                answer["reason"] = err.message().into();
                answer["id"] = id.into();
                answer["session_id"] = to.id.into();
                answer["tab_id"] = to.tab_id.into();
                answer["name"] = to.name.into();
                answer["workspace"] = to.workspace.into();
                held_for.push(answer);
            } else {
                set_state.update(|h| {
                    if let Some(dir) = h.msg_queue.ensure_store_dir() {
                        let _ = h.msg_queue.persist_async(dir);
                    }
                    h.move_queued_messages(sessions);
                });
                if let Some(rx) = direct_rx {
                    direct_waiters.push(msg_queue::DirectWaiter {
                        id,
                        session_id: to.id,
                        tab_id: to.tab_id.clone(),
                        name: to.name.clone(),
                        workspace: to.workspace.clone(),
                        rx,
                    });
                } else {
                    answer["id"] = id.into();
                    answer["session_id"] = to.id.into();
                    answer["tab_id"] = to.tab_id.into();
                    answer["name"] = to.name.into();
                    answer["workspace"] = to.workspace.into();
                    held_for.push(answer);
                }
            }
        } else {
            immediate.push((fate, to));
        }
    }
    let targets: Vec<(Target, Result<Post, String>)> = immediate
        .into_iter()
        .map(|(fate, to)| {
            let live = to.id.and_then(|id| sessions.live(id));
            let post = match (fate, live) {
                (TextFor::Refused(why), _) => Err(why.to_owned()),
                (_, Some(live)) => Post::start(&live, &formatted, true, false, call),
                (_, None) => Err("the tab has no terminal".to_owned()),
            };
            if post.is_ok() {
                if let Some(id) = to.id {
                    set_state.update(|h| {
                        ask::window::clear_stopped(h, id);
                    });
                }
            }
            (to, post)
        })
        .collect();
    let finish = move |answers: Vec<(Target, serde_json::Value)>, extra: Vec<serde_json::Value>| {
        let sent = answers.into_iter().map(|(to, mut answer)| {
            answer["id"] = keep_message(record(&to, &answer)).into();
            answer["session_id"] = to.id.into();
            answer["workspace"] = to.workspace.into();
            answer
        });
        let all: Vec<_> = sent.chain(extra).chain(held_for).collect();
        let mut answer = serde_json::json!({ "deliveries": all });
        if skipped > 0 {
            answer["not_started"] = skipped.into();
        }
        answer
    };
    if targets.is_empty() && direct_waiters.is_empty() {
        return Ok(Reply::Now(finish(Vec::new(), Vec::new())));
    }
    if targets.is_empty() {
        return Ok(Reply::Later(Box::new(move |_| {
            let deadline = Instant::now() + msg_queue::SENDER_WAIT_LIMIT;
            let waited = msg_queue::wait_for_replies(direct_waiters, deadline);
            Ok(finish(Vec::new(), waited))
        })));
    }
    let call = call.clone();
    Ok(Reply::Later(Box::new(move |_| {
        let message = Message {
            text: formatted,
            paste: false,
            call,
            came: Instant::now(),
            whom: deliver::For::Anyone,
            met: deliver::Met::default(),
            guard: deliver::TurnGuard::default(),
        };
        let deadline = Instant::now() + msg_queue::SENDER_WAIT_LIMIT;
        // All tabs and queued idle waiters run concurrently under one shared deadline.
        let (answers, waited) = std::thread::scope(|scope| {
            let waiter_handle = (!direct_waiters.is_empty()).then(|| {
                scope.spawn(move || msg_queue::wait_for_replies(direct_waiters, deadline))
            });
            let all: Vec<_> = targets
                .into_iter()
                .map(|(to, post)| {
                    let message = &message;
                    let post = post.map(|post| scope.spawn(move || post.finish(message)));
                    (to, post)
                })
                .collect();
            let answers = all
                .into_iter()
                .map(|(to, post)| {
                    let answer = post
                        .map_err(|why| (why, Outcome::NotDone))
                        .and_then(|post| {
                            let ended = "the message could not be typed".to_owned();
                            post.join().map_err(|_| (ended, Outcome::Unknown))?
                        });
                    (to, delivery(answer))
                })
                .collect();
            let waited = waiter_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            (answers, waited)
        });
        Ok(finish(answers, waited))
    })))
}

/// A text on the way into a tab.
struct Post {
    to: Arc<dyn SessionTransport>,
    bytes: usize,
    /// It is in the queue already. A text with Enter comes back when the
    /// program has an input box. `None`: the window knows that it has one.
    fate: Option<mpsc::Receiver<live::Fate>>,
}

impl Post {
    /// Called by the window, so that later keys stay behind the text.
    fn start(
        live: &live::Live,
        text: &str,
        enter: bool,
        paste: bool,
        call: &control::Call,
    ) -> Result<Self, String> {
        let (bytes, fate) = if enter && !text.is_empty() && live.reports() {
            (text.len() + 1, None)
        } else {
            let (bytes, fate) = live.send_control_input(text, enter, paste, call)?;
            (bytes, Some(fate))
        };
        Ok(Self {
            to: Arc::clone(live.transport()),
            bytes,
            fate,
        })
    }

    /// Waits until the message is sent or given up. `Ok(None)` when it was
    /// only typed, because the program reports nothing or there is no Enter.
    fn finish(self, message: &Message) -> Result<Option<deliver::Answer>, (String, Outcome)> {
        let (mut begun, mut met) = (false, deliver::Met::default());
        if let Some(fate) = self.fate {
            loop {
                match fate.recv() {
                    Ok(live::Fate::HandedBack(by)) => {
                        met = by;
                        break;
                    }
                    Ok(live::Fate::Typing) => begun = true,
                    Ok(live::Fate::Done(true)) => return Ok(None),
                    // Dropped, with the tab or with rustermd.
                    Ok(live::Fate::Done(false)) | Err(_) => {
                        if !begun && message.call.is_gone() {
                            let why = "the sender did not wait; nothing was typed";
                            return Err((why.to_owned(), Outcome::NotDone));
                        }
                        let (what, outcome) = match begun {
                            true => ("a part of the text may have arrived", Outcome::Unknown),
                            false => ("nothing was typed", Outcome::NotDone),
                        };
                        let why = format!(
                            concat!(
                                "failed to write to terminal: the tab was closed or ",
                                crate::names::daemon!(),
                                " did not answer; {}"
                            ),
                            what
                        );
                        return Err((why, outcome));
                    }
                }
            }
        }
        // The same message can go to other tabs too.
        let message = Message {
            met,
            ..message.clone()
        };
        Ok(Some(deliver(&*self.to, &message)))
    }
}

/// A tab that a message goes to.
struct Target {
    id: Option<SessionId>,
    tab_id: String,
    name: String,
    workspace: String,
}

fn delivery(answer: Result<Option<deliver::Answer>, (String, Outcome)>) -> serde_json::Value {
    let failed = |why: String, outcome| {
        let mut failed = serde_json::json!({ "status": "failed", "reason": why });
        if outcome == Outcome::Unknown {
            failed["outcome"] = serde_json::json!(outcome);
        }
        failed
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err((why, outcome)) => return failed(why, outcome),
    };
    if let Some((why, outcome)) = answer.and_then(deliver::Answer::not_sent) {
        return failed(why, outcome);
    }
    let mut sent = serde_json::json!({ "status": "delivered" });
    if let Some(draft) = answer.and_then(deliver::Answer::draft) {
        sent["draft"] = draft.into();
    }
    sent
}

/// What became of a message that was held. `why`: it was not delivered.
fn settle_message(id: u64, to: Option<SessionId>, why: Option<&str>, outcome_unknown: bool) {
    let status = if why.is_some() { "failed" } else { "delivered" };
    settle_message_outcome(id, to, status, why, outcome_unknown);
}

fn settle_message_status(id: u64, to: Option<SessionId>, status: &str, why: Option<&str>) {
    settle_message_outcome(id, to, status, why, false);
}

fn settle_message_outcome(
    id: u64,
    to: Option<SessionId>,
    status: &str,
    why: Option<&str>,
    outcome_unknown: bool,
) {
    let wakes = {
        let Ok(mut hub) = msg_hub().lock() else {
            return;
        };
        let mut changed = false;
        if let Some(record) = hub.history.iter_mut().rev().find(|r| r.id == id) {
            record.to_session_id = to.or(record.to_session_id);
            record.status = status.to_owned();
            record.reason = why.map(str::to_owned);
            record.outcome_unknown = outcome_unknown;
            changed = true;
        }
        changed.then(|| take_watchers(&hub))
    };
    if let Some(wakes) = wakes {
        notify_msg_hub_watchers(wakes);
    }
}

fn verified_caller_sid(params: &serde_json::Value) -> Result<SessionId, String> {
    // Review item #5: never trust bare session_id/from_session_id params;
    // require the socket-verified `_caller` identity.
    params
        .get("_caller")
        .and_then(|c| c.get("session_id"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "this command must be run from inside a verified tab".to_owned())
}

fn caller_tab_id(params: &serde_json::Value, rusterm: &Rusterm) -> Result<String, String> {
    let sid = verified_caller_sid(params)?;
    let (ws_idx, tab_idx) = find_session_location(rusterm, sid)
        .ok_or_else(|| format!("no open tab for session {sid}"))?;
    Ok(rusterm.workspaces[ws_idx].sessions[tab_idx].tab_id.clone())
}

fn rpc_msg_queue(
    params: &serde_json::Value,
    rusterm: &Rusterm,
) -> Result<serde_json::Value, String> {
    let tab_id = caller_tab_id(params, rusterm)?;
    let messages: Vec<serde_json::Value> = rusterm
        .msg_queue
        .list_for_tab(&tab_id)
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "from_session_id": m.from_session_id,
                "from_label": m.from_label,
                "message": m.raw_message,
                "queued_at_ms": m.queued_at_ms,
            })
        })
        .collect();
    Ok(serde_json::json!({ "messages": messages }))
}

fn rpc_msg_next(
    (state, set_state): Shared,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let tab_id = state.with(|h| caller_tab_id(params, h))?;
    let mut taken = None;
    set_state.update(|h| {
        taken = h.msg_queue.take_next_for_tab(&tab_id);
        if taken.is_some() {
            if let Some(dir) = h.msg_queue.store_dir() {
                let _ = h.msg_queue.persist_async(dir);
            }
        }
    });
    let Some(msg) = taken else {
        return Ok(serde_json::json!({ "message": serde_json::Value::Null }));
    };
    let to_sid = state.with(|h| h.place_of(&tab_id).and_then(|p| h.tab_at(p).live));
    if let Some(id) = to_sid {
        set_state.update(|h| {
            ask::window::clear_stopped(h, id);
        });
    }
    if let Some(reply) = &msg.direct_reply {
        reply.send_once(msg_queue::taken_reply_json(&msg, to_sid));
    }
    settle_message_status(msg.id, to_sid, "taken", None);
    Ok(serde_json::json!({
        "message": {
            "id": msg.id,
            "from_session_id": msg.from_session_id,
            "from_label": msg.from_label,
            "message": msg.raw_message,
            "queued_at_ms": msg.queued_at_ms,
        }
    }))
}

fn rpc_msg_withdraw(
    (_state, set_state): Shared,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let id = params
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "missing required parameter 'id'".to_owned())?;
    let caller_sid = verified_caller_sid(params)?;
    let mut outcome = Err(msg_queue::WithdrawError::NotFound);
    set_state.update(|h| {
        outcome = h.msg_queue.withdraw(id, Some(caller_sid));
        if outcome.is_ok() {
            if let Some(dir) = h.msg_queue.store_dir() {
                let _ = h.msg_queue.persist_async(dir);
            }
        }
    });
    let removed = outcome.map_err(|err| err.message().to_owned())?;
    if let Some(reply) = &removed.direct_reply {
        reply.send_once(msg_queue::withdrawn_reply_json(&removed));
    }
    settle_message_status(removed.id, None, "withdrawn", None);
    Ok(serde_json::json!({ "id": removed.id, "status": "withdrawn" }))
}

fn restore_msg_history_snapshot(loaded: msg_queue::RestartLoad) {
    let wakes = {
        let Ok(mut hub) = msg_hub().lock() else {
            return;
        };
        let mut changed = false;
        let mut push = |msg: msg_queue::QueuedMsg,
                        status: &str,
                        reason: Option<&str>,
                        outcome_unknown: bool| {
            if msg.id > hub.next_id {
                hub.next_id = msg.id;
            }
            if hub.history.len() >= 500 {
                hub.history.pop_front();
            }
            hub.history.push_back(MsgRecord {
                profile_id: msg.profile_id,
                id: msg.id,
                from_session_id: msg.from_session_id,
                from_tab_id: None,
                from_label: msg.from_label,
                tab_id: msg.tab_id,
                to_session_id: msg.expected_live,
                to_name: None,
                workspace: msg.workspace,
                message: msg.raw_message,
                status: status.to_owned(),
                reason: reason.map(str::to_owned),
                outcome_unknown,
                sent_at_ms: msg.queued_at_ms,
            });
            changed = true;
        };
        for msg in loaded.failed_unknown {
            push(msg, "failed", Some(msg_queue::UNKNOWN_AFTER_RESTART), true);
        }
        for (msg, reason) in loaded.failed_rejected {
            push(msg, "failed", Some(reason), false);
        }
        for msg in loaded.queued {
            push(msg, "queued", None, false);
        }
        changed.then(|| take_watchers(&hub))
    };
    if let Some(wakes) = wakes {
        notify_msg_hub_watchers(wakes);
    }
}

/// Puts a message into the history and returns its number there.
fn keep_message(mut record: MsgRecord) -> u64 {
    let (id, wakes) = {
        let Ok(mut hub) = msg_hub().lock() else {
            return 0;
        };
        hub.next_id += 1;
        record.id = hub.next_id;
        if hub.history.len() >= 500 {
            hub.history.pop_front();
        }
        let id = record.id;
        hub.history.push_back(record);
        (id, take_watchers(&hub))
    };
    notify_msg_hub_watchers(wakes);
    id
}

fn rpc_msg_history(
    params: &serde_json::Value,
    rusterm: &Rusterm,
) -> Result<serde_json::Value, String> {
    let profile_id = &rusterm.profile.id;
    let ws_filter = params.get("workspace").and_then(serde_json::Value::as_str);
    let sid_filter = params.get("session_id").and_then(serde_json::Value::as_u64);
    let numbered = || {
        let mut tabs = rusterm.workspaces.iter().flat_map(|ws| &ws.sessions);
        let tab = tabs.find(|tab| sid_filter.is_some() && tab.live == sid_filter)?;
        Some(tab.tab_id.as_str())
    };
    let tab_filter = params.get(NAMED_TAB).and_then(serde_json::Value::as_str);
    let tab_filter = tab_filter.or_else(numbered);
    let limit = params
        .get("limit")
        .and_then(serde_json::Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(50))
        .unwrap_or(50)
        .clamp(1, 500);
    let messages: Vec<serde_json::Value> = if let Ok(hub) = msg_hub().lock() {
        hub.history
            .iter()
            .rev()
            .filter(|r| r.profile_id == *profile_id)
            .filter(|r| ws_filter.is_none_or(|w| r.workspace == w))
            .filter(|r| {
                sid_filter.is_none_or(|id| {
                    r.to_session_id == Some(id)
                        || r.from_session_id == Some(id)
                        || tab_filter == Some(r.tab_id.as_str())
                })
            })
            .take(limit)
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "from_session_id": r.from_session_id,
                    "from_label": r.from_label,
                    "to_session_id": r.to_session_id,
                    "workspace": r.workspace,
                    "message": r.message,
                    "status": r.status,
                    "reason": r.reason,
                    "sent_at_ms": r.sent_at_ms,
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(serde_json::json!({ "messages": messages }))
}

fn rpc_tab_status(
    state: ReadSignal<Rusterm>,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    // A tab with no shell is still named by its id.
    let cold = state.with(|rusterm| {
        let raw = params.get("session_id").or_else(|| params.get("target"))?;
        let id = tab_id::normalized(raw.as_str()?.trim())?;
        let (ws_idx, tab_idx) = find_tab(rusterm, &id)?;
        tab_info_json(rusterm, sessions, ws_idx, tab_idx)
    });
    if let Some(info) = cold {
        return Ok(info);
    }
    let (ws_idx, tab_idx, _) = state.with(|rusterm| locate(rusterm, params))?;
    state
        .with(|rusterm| tab_info_json(rusterm, sessions, ws_idx, tab_idx))
        .ok_or_else(|| "the tab is gone".to_owned())
}

fn rpc_tab_read(
    state: ReadSignal<Rusterm>,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
) -> Result<Reply, String> {
    let (_, _, session_id) = state.with(|rusterm| resolve_target_session(rusterm, params))?;
    sessions.check_control_access(session_id)?;
    let live = sessions
        .live(session_id)
        .ok_or_else(|| format!("session {session_id} not found"))?;
    let requested = params
        .get("lines")
        .and_then(serde_json::Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(2000))
        .unwrap_or(80);
    let limit = requested.clamp(1, 2000);
    let tab = Arc::clone(live.transport());
    Ok(Reply::Later(Box::new(move |_| {
        let lines = tab.tail_lines(limit);
        let text = lines.join("\n");
        Ok(serde_json::json!({
            "session_id": session_id,
            "lines": lines,
            "text": text,
        }))
    })))
}

fn rpc_tab_send(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    params: &serde_json::Value,
    call: &control::Call,
) -> Result<Reply, String> {
    let to = text_target(state, sessions, params)?;
    let text = params
        .get("text")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing required parameter 'text'".to_owned())?;
    let enter = params
        .get("enter")
        .or_else(|| params.get("submit"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let paste = params
        .get("paste")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let fate = state.with(|h| h.text_for(&to.tab_id, sessions));
    if let TextFor::Refused(why) = fate {
        return Err(format!("not sent: {why}"));
    }
    if fate == TextFor::Waits {
        let record = MsgRecord {
            profile_id: state.with(|h| h.profile.id.clone()),
            id: 0,
            from_session_id: None,
            from_tab_id: None,
            from_label: crate::names::CLI.to_owned(),
            tab_id: to.tab_id.clone(),
            to_session_id: to.id,
            to_name: (!to.name.is_empty()).then(|| to.name.clone()),
            workspace: to.workspace,
            message: text.to_owned(),
            status: String::new(),
            reason: None,
            outcome_unknown: false,
            sent_at_ms: msg_queue::now_ms(),
        };
        if !call.begin() {
            return Err("the sender did not wait; nothing was typed".to_owned());
        }
        let held = Held {
            text: text.to_owned(),
            enter,
            paste,
            target: None,
            history: History::IfItFails(Box::new(record)),
        };
        set_state.update(|h| h.hold_text(&to.tab_id, held, sessions));
        return Ok(Reply::Now(serde_json::json!({
            "sent": false,
            "starting": true,
            "session_id": to.id,
            "tab_id": to.tab_id,
            "name": to.name,
        })));
    }
    let session_id = to.id.ok_or_else(|| has_not_started(&to.name))?;
    let live = sessions
        .live(session_id)
        .ok_or_else(|| format!("session {session_id} not found"))?;

    let post = Post::start(&live, text, enter, paste, call)?;
    set_state.update(|h| {
        ask::window::clear_stopped(h, session_id);
    });
    let text = text.to_owned();
    let call = call.clone();
    Ok(Reply::Later(Box::new(move |_| {
        let bytes = post.bytes;
        let message = Message {
            text,
            paste,
            call,
            came: Instant::now(),
            whom: match enter {
                true => deliver::For::Anyone,
                false => deliver::For::ClaudeKeys { enter },
            },
            met: deliver::Met::default(),
            guard: deliver::TurnGuard::default(),
        };
        let refused = |(why, outcome): (String, Outcome)| {
            if outcome == Outcome::Unknown {
                message.call.is_in_doubt();
            }
            why
        };
        let answer = post.finish(&message).map_err(refused)?;
        if let Some(not_sent) = answer.and_then(deliver::Answer::not_sent) {
            return Err(format!("not sent: {}", refused(not_sent)));
        }
        let mut sent = serde_json::json!({
            "sent": true,
            "session_id": session_id,
            "bytes": bytes,
        });
        if let Some(draft) = answer.and_then(deliver::Answer::draft) {
            sent["draft"] = draft.into();
        }
        Ok(sent)
    })))
}

#[cfg(test)]
#[path = "start_threads_tests.rs"]
mod start_threads_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Alone;
    use surface_app::{Application, Event};
    use surface_app::{KeyPress, Runtime};

    fn session(status: Status) -> Session {
        Session::new("~/dev/repo", Some("main"), Program::Claude, status)
    }

    fn rusterm() -> Rusterm {
        Rusterm::new(vec![
            Workspace::new(
                "alpha",
                vec![session(Status::Running), session(Status::Waiting)],
            ),
            Workspace::new("beta", vec![session(Status::Done)]),
            Workspace::new(
                "Gamma",
                vec![session(Status::Idle), session(Status::Waiting)],
            ),
        ])
    }

    /// `rusterm` with the Inspector open, in a window with room for it.
    fn inspecting(mut rusterm: Rusterm) -> Rusterm {
        rusterm.window = (1280., 800.);
        rusterm.inspector_open = true;
        rusterm
    }

    #[test]
    fn the_hive_preview_launcher_has_its_own_data_folder() {
        assert_eq!(super::channel("rusterm", false), "rusterm");
        assert_eq!(super::channel("rusterm", true), "rusterm-hive");
        assert_eq!(super::channel("rusterm-preview", false), "rusterm-preview");
    }

    #[test]
    fn session_name_is_the_last_folder_part() {
        let at = |folder: &str| Session::new(folder, None, Program::Shell, Status::Idle);
        assert_eq!(at("~/dev/checkout/api-gateway").name(), "api-gateway");
        assert_eq!(at("~/notes/").name(), "notes");
        assert_eq!(at("/").name(), "/");
    }

    #[test]
    fn closing_a_tab_keeps_the_selected_one_selected() {
        let names = |app: &Rusterm| {
            let workspace = &app.workspaces[0];
            (workspace.sessions.len(), workspace.selected)
        };
        let mut app = rusterm();
        app.open_session(session(Status::Done));
        assert_eq!(names(&app), (3, 2));
        assert!(app.close_session(9).is_none());
        app.close_session(0);
        assert_eq!(names(&app), (2, 1));
        assert_eq!(app.workspaces[0].sessions[1].status, Status::Done);
        app.close_session(1);
        assert_eq!(names(&app), (1, 0));
        app.close_session(0);
        assert_eq!(names(&app), (0, 0));
    }

    #[test]
    fn a_restored_tab_has_its_folder_name_and_no_shell() {
        let saved = Saved {
            inactive: vec![],
            profile_index: 0,
            inspector_open: false,
            inspector_sections: Vec::new(),
            plain_terminal: false,
            active: SavedDesk {
                filter: String::new(),
                profile: Default::default(),
                selected: 0,
                workspaces: vec![SavedWorkspace {
                    worktree_layout: Default::default(),
                    name: "a".to_owned(),
                    folder: None,
                    selected: 0,
                    pinned: false,
                    tab_sort: SortOrder::Manual,
                    features: FeatureOverrides::default(),
                    console_tab_id: None,
                    tabs: vec![
                        SavedTab {
                            auth_source: Default::default(),
                            tab_id: Some(tab_id::new()),
                            folder: Some("/x/api".into()),
                            pinned: false,
                            claude_session_id: None,
                            waiting_claude_session_id: None,
                            further_waiting_session_ids: Vec::new(),
                            other_agent: None,
                            resume_pending: false,
                            own_waits: false,
                            session_name: None,
                            former_name: None,
                            named_here: false,
                            claude_name: None,
                            last_status: None,
                            task_summary: None,
                            claude_efforts: Default::default(),
                            read_only: false,
                            read_only_sessions: Default::default(),
                            features: FeatureOverrides::default(),
                        },
                        SavedTab {
                            auth_source: Default::default(),
                            tab_id: Some(tab_id::new()),
                            folder: None,
                            pinned: false,
                            claude_session_id: None,
                            waiting_claude_session_id: None,
                            further_waiting_session_ids: Vec::new(),
                            other_agent: None,
                            resume_pending: false,
                            own_waits: false,
                            session_name: None,
                            former_name: None,
                            named_here: false,
                            claude_name: None,
                            last_status: None,
                            task_summary: None,
                            claude_efforts: Default::default(),
                            read_only: false,
                            read_only_sessions: Default::default(),
                            features: FeatureOverrides::default(),
                        },
                    ],
                }],
                workspace_sort: SortOrder::Manual,
            },
            font_size: None,
            features: GlobalFeatureFlags::default(),
        };
        let app = Rusterm::restored(&saved, |path| path.display().to_string());
        let tabs = &app.workspaces[0].sessions;
        let shown: Vec<_> = tabs.iter().map(|s| (s.name(), s.status, s.live)).collect();
        assert_eq!(
            shown,
            [("api", Status::Idle, None), ("~", Status::Idle, None)]
        );
        assert_eq!(app.saved(), saved);
    }

    #[test]
    fn selection_ignores_indexes_out_of_range() {
        let mut app = rusterm();
        app.select_workspace(9);
        app.select_session(9);
        assert_eq!((app.selected, app.workspaces[0].selected), (0, 0));
    }

    #[test]
    fn each_workspace_remembers_its_tab() {
        let mut app = rusterm();
        app.select_session(1);
        app.select_workspace(2);
        app.select_workspace(0);
        assert_eq!(app.workspaces[0].selected, 1);
    }

    #[test]
    fn next_waiting_crosses_workspaces_and_wraps() {
        let mut app = rusterm();
        let at = |app: &Rusterm| (app.selected, app.workspaces[app.selected].selected);
        app.select_next_waiting();
        assert_eq!(at(&app), (0, 1));
        app.select_next_waiting();
        assert_eq!(at(&app), (2, 1));
        app.select_next_waiting();
        assert_eq!(at(&app), (0, 1));
    }

    #[test]
    fn next_waiting_does_nothing_when_no_session_waits() {
        let mut app = Rusterm::new(vec![Workspace::new("only", vec![session(Status::Done)])]);
        app.select_next_waiting();
        assert_eq!(app.selected, 0);
        Rusterm::new(Vec::new()).select_next_waiting();
    }

    #[test]
    fn workspace_steps_wrap_in_both_directions() {
        let mut app = rusterm();
        app.previous_workspace();
        assert_eq!(app.selected, 2);
        app.next_workspace();
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn filter_hides_rows_without_changing_indexes() {
        let mut app = rusterm();
        app.filter = " GAM ".into();
        assert_eq!(app.visible(), vec![2]);
        app.filter = String::new();
        assert_eq!(app.visible(), vec![0, 1, 2]);
    }

    #[test]
    fn counts_add_up_across_workspaces() {
        let app = rusterm();
        assert_eq!(app.count(Status::Waiting), 2);
        assert_eq!(app.count(Status::Running), 1);
        assert_eq!(app.count(Status::Done), 1);
    }

    fn runtime(rusterm: Rusterm) -> Runtime<WeaveApp> {
        Runtime::new(app(|| {}, rusterm)).expect("the view is valid")
    }

    /// Three workspaces in which every session has its own folder, so the
    /// view tells which one is shown.
    fn shown_rusterm() -> Rusterm {
        let at = |folder: &str, status| Session::new(folder, None, Program::Shell, status);
        Rusterm::new(vec![
            Workspace::new(
                "alpha",
                vec![at("~/a1", Status::Running), at("~/a2", Status::Waiting)],
            ),
            Workspace::new("beta", vec![at("~/b1", Status::Done)]),
            Workspace::new(
                "Gamma",
                vec![at("~/g1", Status::Idle), at("~/g2", Status::Waiting)],
            ),
        ])
    }

    /// The command line of the session the terminal area shows.
    fn shown(runtime: &Runtime<WeaveApp>) -> String {
        let dom = runtime.dom();
        let terminal = dom.by_id("terminal").expect("a session is shown");
        let command = dom.children(terminal).next().expect("the command line");
        dom.get(command).unwrap().name().to_owned()
    }

    /// The names of the workspaces the sidebar shows.
    fn rows(runtime: &Runtime<WeaveApp>) -> Vec<String> {
        let dom = runtime.dom();
        (0..9)
            .filter_map(|index| dom.by_id(&format!("workspace-{index}")))
            .map(|id| dom.get(id).unwrap().name().to_owned())
            .collect()
    }

    /// Sends a Command chord and returns whether a shortcut took it.
    fn chord(runtime: &mut Runtime<WeaveApp>, text: &str, shift: bool) -> bool {
        let modifiers = Modifiers {
            meta: true,
            shift,
            ..Modifiers::default()
        };
        let press = KeyPress::new(Key::Character(text.to_owned()), modifiers);
        runtime.shortcut(&press).unwrap()
    }

    #[test]
    fn sample_data_has_no_workspace_to_make() {
        let mut ui = runtime(shown_rusterm());
        ui.activate("new-workspace").ok();
        assert!(ui.dom().by_id("new-workspace-dialog").is_none());
    }

    /// The window with a shell that does not start and with `form` open.
    fn with_dialog(form: Form) -> Runtime<WeaveApp> {
        let app = WeaveApp::new(
            || {},
            |cx| {
                let (woken, _) = cx.channel();
                let (answered, _) = cx.channel();
                let (telemetry_tx, _) = cx.channel();
                let (sys_tx, _) = cx.channel();
                let sessions = Sessions::new(
                    || Err("no shell".to_owned()),
                    Clipboard::memory(),
                    woken,
                    answered,
                    telemetry_tx,
                    sys_tx,
                    Arc::new(|_, _| {}),
                );
                let mut rusterm = shown_rusterm();
                rusterm.form = Some(form);
                view_of(cx, signal(rusterm), Some(Rc::new(sessions)), None)
            },
        );
        Runtime::new(app).expect("the view is valid")
    }

    #[test]
    fn only_the_chosen_row_of_the_list_is_filled() {
        let mut form = Form::default();
        form.type_folder("/a".to_owned());
        form.list_arrived(
            ["/ab", "/ac"]
                .map(|path| new_workspace::Row {
                    path: path.to_owned(),
                    git: false,
                })
                .into(),
            Default::default(),
        );
        form.choose(false);
        let ui = with_dialog(form);
        let fill = |row: &str| {
            let dom = ui.dom();
            dom.get(dom.by_id(row).expect("a row"))
                .unwrap()
                .style()
                .background
        };
        assert_eq!(fill("folder-row-1"), look::SECONDARY_CONTAINER);
        assert_ne!(fill("folder-row-0"), look::SECONDARY_CONTAINER);
    }

    #[test]
    fn stable_ignores_preview_sockets_and_preserves_explicit_test_sockets() {
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        for kind in ["ctl", "pty"] {
            assert_eq!(
                instance_socket(
                    format!("/tmp/rusterm-preview-{kind}-{uid}.sock").into(),
                    kind
                ),
                PathBuf::from(format!("/tmp/rusterm-{kind}-{uid}.sock"))
            );
            let custom = PathBuf::from("/tmp/private-test.sock");
            assert_eq!(instance_socket(custom.clone(), kind), custom);
        }
    }

    #[test]
    fn view_builds_a_runtime() {
        assert_eq!(runtime(Rusterm::default()).app().title(), "Rusterm");
        runtime(Rusterm::new(Vec::new()));
    }

    #[test]
    fn presses_select_workspaces_and_tabs() {
        let mut ui = runtime(shown_rusterm());
        assert_eq!(shown(&ui), "shell in ~/a1");
        ui.activate("session-1").unwrap();
        assert_eq!(shown(&ui), "shell in ~/a2");
        ui.activate("workspace-2").unwrap();
        assert_eq!(shown(&ui), "shell in ~/g1");
        ui.activate("workspace-0").unwrap();
        assert_eq!(shown(&ui), "shell in ~/a2", "the tab is remembered");
    }

    #[test]
    fn command_j_shows_the_next_waiting_session() {
        let mut ui = runtime(shown_rusterm());
        for expected in ["~/a2", "~/g2", "~/a2"] {
            assert!(chord(&mut ui, "j", false));
            assert_eq!(shown(&ui), format!("shell in {expected}"));
        }
    }

    /// Sends Command with a named key as the host does: the handler of the
    /// focused node first, then the shortcuts.
    fn command_key(runtime: &mut Runtime<WeaveApp>, key: Key) -> bool {
        let modifiers = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        let press = KeyPress::new(key, modifiers);
        assert!(!runtime.key(&press).unwrap(), "a handler took it");
        runtime.shortcut(&press).unwrap()
    }

    #[test]
    fn command_digits_select_workspaces() {
        let mut ui = runtime(shown_rusterm());
        assert!(chord(&mut ui, "3", false));
        assert_eq!(shown(&ui), "shell in ~/g1");
        assert!(chord(&mut ui, "2", false));
        assert_eq!(shown(&ui), "shell in ~/b1");
        chord(&mut ui, "4", false);
        chord(&mut ui, "9", false);
        assert_eq!(shown(&ui), "shell in ~/b1", "there is no such workspace");
        assert!(chord(&mut ui, "1", false));
        assert_eq!(shown(&ui), "shell in ~/a1");
    }

    #[test]
    fn command_arrows_step_tabs_and_workspaces() {
        let mut ui = runtime(shown_rusterm());
        for (key, expected) in [
            (Key::ArrowRight, "~/a2"),
            (Key::ArrowRight, "~/a1"),
            (Key::ArrowLeft, "~/a2"),
            // The other workspaces, each with the tab it had.
            (Key::ArrowDown, "~/b1"),
            (Key::ArrowRight, "~/b1"),
            (Key::ArrowDown, "~/g1"),
            (Key::ArrowDown, "~/a2"),
            (Key::ArrowUp, "~/g1"),
        ] {
            assert!(command_key(&mut ui, key.clone()), "{key:?}");
            assert_eq!(shown(&ui), format!("shell in {expected}"), "{key:?}");
        }
    }

    #[test]
    fn command_shift_brackets_step_tabs() {
        let mut ui = runtime(shown_rusterm());
        for (previous, next) in [("[", "]"), ("{", "}")] {
            assert!(chord(&mut ui, previous, true));
            assert_eq!(shown(&ui), "shell in ~/a2");
            assert!(chord(&mut ui, next, true));
            assert_eq!(shown(&ui), "shell in ~/a1");
        }
        assert!(!chord(&mut ui, "]", false), "Shift is part of the chord");
    }

    #[test]
    fn tab_steps_go_around_more_than_nine_tabs() {
        let tabs = (0..12).map(|_| session(Status::Idle)).collect();
        let mut app = Rusterm::new(vec![Workspace::new("many", tabs)]);
        app.previous_tab();
        assert_eq!(app.workspaces[0].selected, 11);
        app.next_tab();
        assert_eq!(app.workspaces[0].selected, 0);
        let mut none = Rusterm::new(Vec::new());
        none.next_tab();
        none.previous_tab();
    }

    #[test]
    fn a_digit_counts_the_workspaces_the_filter_hides() {
        let mut ui = runtime(shown_rusterm());
        ui.activate("workspace-filter").unwrap();
        ui.dispatch(Event::Text("gam".into())).unwrap();
        assert!(chord(&mut ui, "2", false));
        assert_eq!(shown(&ui), "shell in ~/b1", "beta is still the second");
        // The field does not keep Command and an arrow for its text.
        assert!(command_key(&mut ui, Key::ArrowDown));
        assert!(command_key(&mut ui, Key::ArrowLeft));
        assert_eq!(shown(&ui), "shell in ~/g2");
        assert_eq!(rows(&ui), ["Gamma"], "the filter stays");
    }

    #[test]
    fn the_bar_shows_the_keys_in_order() {
        let ui = runtime(shown_rusterm());
        let dom = ui.dom();
        let mut left = vec![dom.by_id("status-bar").expect("the bar")];
        let mut texts = Vec::new();
        while let Some(node) = left.pop() {
            let name = dom.get(node).unwrap().name();
            if !name.is_empty() && name != "Shortcuts" {
                texts.push(name.to_owned());
            }
            let children: Vec<_> = dom.children(node).collect();
            left.extend(children.into_iter().rev());
        }
        assert_eq!(
            texts,
            [
                "⌘T",
                "New tab",
                "⌘← →",
                "Switch tab",
                "⌘P",
                "Go to tab",
                "⌘1-9",
                "Workspace",
                "⌘J",
                "Next waiting",
                "⌘F",
                "Find",
                "⌘I",
                "Inspector"
            ]
        );
    }

    #[test]
    fn typing_in_the_filter_hides_rows_and_keeps_the_shortcuts() {
        let mut ui = runtime(shown_rusterm());
        assert_eq!(rows(&ui), ["alpha", "beta", "Gamma"]);
        ui.activate("workspace-filter").unwrap();
        ui.dispatch(Event::Text("gam".into())).unwrap();
        assert_eq!(rows(&ui), ["Gamma"]);
        assert_eq!(shown(&ui), "shell in ~/a1", "the selection stays");
        assert!(chord(&mut ui, "j", false));
        assert_eq!(shown(&ui), "shell in ~/a2");
        ui.dispatch(Event::Text("x".into())).unwrap();
        assert!(rows(&ui).is_empty());
    }

    #[test]
    fn hidden_tab_wake_updates_metadata_without_rebuilding_cell_grid() {
        let mut options = SpawnOptions::new("/bin/sh", "/")
            .args([
                "-c",
                "echo initial; printf '\\033]7501;state=working:app=claude-code\\033\\\\'; echo more; read x",
            ])
            .env("PATH", "/usr/bin:/bin");
        options.alone();
        let live = live::Live::start(0, options, Clipboard::memory(), |_| {}).unwrap();
        // Wait until status is reported.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.status().is_none() {
            assert!(std::time::Instant::now() < deadline, "status never arrived");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        live.set_visible(false);
        let before = live.redraw_count();
        // Simulate receiving a wake for a hidden session: must not rebuild CellGrid.
        let mut rusterm = Rusterm::new(vec![Workspace::new(
            "w",
            vec![
                {
                    let mut s = Session::new("/", None, Program::Shell, Status::Idle);
                    s.live = Some(0);
                    s
                },
                {
                    let mut s = Session::new("/", None, Program::Shell, Status::Idle);
                    s.live = Some(1);
                    s
                },
            ],
        )]);
        rusterm.workspaces[0].selected = 1; // tab 0 is hidden!
        apply_wake_for_test(&mut rusterm, 0, &live);
        assert_eq!(
            live.redraw_count(),
            before,
            "hidden tab must not rebuild CellGrid on wake"
        );
        assert_eq!(rusterm.workspaces[0].sessions[0].status, Status::Running);
        assert_eq!(rusterm.workspaces[0].sessions[0].program, Program::Claude);
        // Switching back to tab 0 refreshes its grid on demand.
        live.set_visible(true);
        assert!(live.redraw_count() > before);
    }

    #[test]
    fn transient_changes_do_not_trigger_redundant_saves() {
        let mut rusterm = shown_rusterm();
        let mut last = Some(rusterm.saved());
        // Filters belong to the selected profile, including across a restart.
        rusterm.filter = "gam".into();
        let filtered = next_if_changed(&mut last, &rusterm).unwrap();
        assert_eq!(
            Rusterm::restored(&filtered, |_| String::new()).filter,
            "gam"
        );
        // Transient UI/metrics updates must not trigger a save.
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        rusterm.window = (1200., 800.);
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        rusterm.workspaces[0].sessions[0].progress = Some(50);
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        rusterm.sys_metrics = Some(SystemMetrics::default());
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        // Real status/summary/claude_session_id transitions trigger one save,
        // and repeating with no change triggers none.
        rusterm.workspaces[0].sessions[0].status = Status::Done;
        assert!(next_if_changed(&mut last, &rusterm).is_some());
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        rusterm.workspaces[0].sessions[0].task_summary = Some("Shipped PR".to_owned());
        assert!(next_if_changed(&mut last, &rusterm).is_some());
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        rusterm.workspaces[0].sessions[0].claude_session_id =
            Some("550e8400-e29b-41d4-a716-446655440000".to_owned());
        assert!(next_if_changed(&mut last, &rusterm).is_some());
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        rusterm.workspaces[0].sessions[0].session_name = Some("qa:console".to_owned());
        assert!(next_if_changed(&mut last, &rusterm).is_some());
        assert!(next_if_changed(&mut last, &rusterm).is_none());
        // Persistent change (selecting another tab) triggers one save.
        rusterm.select_session(1);
        assert!(next_if_changed(&mut last, &rusterm).is_some());
        // Repeating with no change triggers no save.
        assert!(next_if_changed(&mut last, &rusterm).is_none());
    }

    #[test]
    fn a_cleared_name_of_a_folder_named_main_is_the_folder_above() {
        for (folder, name) in [
            ("/repos/rusterm/main", "rusterm"),
            ("/repos/rusterm/main/", "rusterm"),
            ("/repos/a\nb/main", "a?b"),
            // Any other folder keeps its last part.
            ("/repos/rusterm", "rusterm"),
            ("/repos/rusterm/main-wt", "main-wt"),
            ("/repos/rusterm/Main", "Main"),
            ("/repos/main/docs", "docs"),
            // There is no name above it.
            ("/main", "main"),
            ("/", "/"),
        ] {
            let mut app = rusterm();
            app.workspaces[0].folder = Some(PathBuf::from(folder));
            app.rename_workspace(0, "given");
            assert_eq!(app.workspaces[0].name, "given", "{folder}");
            app.rename_workspace(0, " ");
            assert_eq!(app.workspaces[0].name, name, "renamed: {folder}");

            let mut app = rusterm();
            app.workspaces[0].name = "given".to_owned();
            // A new folder alone changes no name.
            app.update_workspace(0, Some(PathBuf::from(folder)), None);
            assert_eq!(app.workspaces[0].name, "given", "{folder}");
            app.update_workspace(0, None, Some(""));
            assert_eq!(app.workspaces[0].name, name, "updated: {folder}");
        }
    }

    #[test]
    fn rename_workspace_trims_and_falls_back_to_folder_or_tilde() {
        let mut app = rusterm();
        app.workspaces[0].folder = Some(PathBuf::from("/Users/dev/checkout/api-gateway"));
        app.workspaces[1].folder = None;

        app.rename_workspace(0, "  Payments Core  ");
        assert_eq!(app.workspaces[0].name, "Payments Core");

        // Empty or whitespace falls back to folder basename.
        app.rename_workspace(0, "   ");
        assert_eq!(app.workspaces[0].name, "api-gateway");

        // Control characters are replaced cleanly.
        app.rename_workspace(0, "ops\nprod");
        assert_eq!(app.workspaces[0].name, "ops?prod");

        // Empty name with no folder falls back to "~".
        app.rename_workspace(1, "");
        assert_eq!(app.workspaces[1].name, "~");

        // Out-of-range index is a no-op.
        app.rename_workspace(99, "nope");
        assert_eq!(app.workspaces.len(), 3);
    }

    #[test]
    fn move_workspace_reorders_and_tracks_selected_workspace() {
        fn names(app: &Rusterm) -> Vec<&str> {
            app.workspaces.iter().map(|w| w.name.as_str()).collect()
        }
        let mut app = rusterm();
        assert_eq!(app.selected, 0);

        // Bounds & no-op checks.
        assert!(!app.move_workspace(0, -1));
        assert!(!app.move_workspace(2, 1));
        assert!(!app.move_workspace(1, 0));
        assert!(!app.move_workspace(9, 1));

        // Move selected workspace (0 -> 1).
        assert!(app.move_workspace(0, 1));
        assert_eq!(names(&app), ["beta", "alpha", "Gamma"]);
        assert_eq!(app.selected, 1);

        // Move unselected workspace across selected (2 -> 0).
        assert!(app.move_workspace(2, -2));
        assert_eq!(names(&app), ["Gamma", "beta", "alpha"]);
        assert_eq!(app.selected, 2, "alpha stays selected");

        // Move unselected workspace from before selected to after selected (0 -> 2).
        assert!(app.move_workspace(0, 2));
        assert_eq!(names(&app), ["beta", "alpha", "Gamma"]);
        assert_eq!(app.selected, 1, "alpha still stays selected");
    }

    #[test]
    fn close_workspace_returns_live_ids_and_never_leaves_rusterm_empty() {
        let mut app = rusterm();
        app.workspaces[0].sessions[0].live = Some(10);
        app.workspaces[0].sessions[1].live = Some(11);
        app.workspaces[1].sessions[0].live = Some(20);
        app.workspaces[2].sessions[0].live = Some(30);
        app.selected = 1;

        // Closing workspace before selected decrements selected.
        assert_eq!(app.close_workspace(0), vec![10, 11]);
        assert_eq!(app.selected, 0);
        assert_eq!(app.workspaces[0].name, "beta");

        // Closing last index clamps selected.
        app.selected = 1;
        assert_eq!(app.close_workspace(1), vec![30]);
        assert_eq!(app.selected, 0);
        assert_eq!(app.workspaces[0].name, "beta");

        // Closing the final workspace creates a fresh default "~" workspace.
        app.filter = "beta".to_owned();
        assert_eq!(app.close_workspace(0), vec![20]);
        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.selected, 0);
        assert_eq!(app.workspaces[0].name, "~");
        assert_eq!(app.workspaces[0].sessions.len(), 1);
        assert_eq!(app.workspaces[0].sessions[0].folder, "~");
        assert!(app.filter.is_empty());

        // Out-of-range returns empty.
        assert!(app.close_workspace(5).is_empty());
    }

    #[test]
    fn font_size_zoom_clamps_and_persists_only_when_non_default() {
        let mut app = shown_rusterm();
        assert_eq!(app.font_size, FONT_SIZE_DEFAULT);
        assert_eq!(app.saved().font_size, None);

        assert_eq!(app.zoom_in(), 14.0);
        assert_eq!(app.saved().font_size, Some(14.0));

        // Clamp upper bound.
        for _ in 0..30 {
            app.zoom_in();
        }
        assert_eq!(app.font_size, FONT_SIZE_MAX);

        // Clamp lower bound.
        for _ in 0..40 {
            app.zoom_out();
        }
        assert_eq!(app.font_size, FONT_SIZE_MIN);

        // Non-finite resets to default.
        assert_eq!(app.set_font_size(f32::NAN), FONT_SIZE_DEFAULT);
        assert_eq!(app.saved().font_size, None);

        // Restore clamps out-of-range saved values.
        let mut saved = app.saved();
        saved.font_size = Some(42.0);
        let restored = Rusterm::restored(&saved, |p| p.display().to_string());
        assert_eq!(restored.font_size, FONT_SIZE_MAX);
    }

    #[test]
    fn ensure_rush_login_arg_injects_dash_l_only_for_non_fallback_empty_args() {
        let make = |program: &str, args: &[&str], fallback: bool| {
            let mut options = SpawnOptions::new(program, "/tmp");
            options.args = args.iter().map(Into::into).collect();
            let mut launch = Launch { options, fallback };
            ensure_rush_login_arg(&mut launch);
            launch.options.args
        };

        assert_eq!(make("/Users/me/.local/bin/rush", &[], false), ["-l"]);
        assert_eq!(make("rush", &[], false), ["-l"]);
        // Already has args: do not append or duplicate.
        assert_eq!(
            make("/opt/homebrew/bin/rush", &["-c", "echo hi"], false),
            ["-c", "echo hi"]
        );
        assert_eq!(make("/opt/homebrew/bin/rush", &["-l"], false), ["-l"]);
        // Fallback or non-rush shells are untouched.
        assert!(make("/bin/zsh", &[], true).is_empty());
        assert!(make("/bin/sh", &[], false).is_empty());
        assert!(make("/Users/me/.local/bin/rush", &[], true).is_empty());
    }

    #[test]
    fn shown_state_maps_claude_codex_agy_and_unknown_apps() {
        assert_eq!(Program::Claude.label(), "claude");
        assert_eq!(Program::Codex.label(), "codex");
        assert_eq!(Program::Agy.label(), "agy");
        assert_eq!(Program::Shell.label(), "shell");

        let report = |app: Option<&str>, state: State| ProgramStatus {
            state,
            app: app.map(str::to_owned),
            kind: None,
            title: None,
            message: None,
            progress: None,
            subtasks: 0,
            job: None,
        };

        for (app, expected) in [
            (Some("claude-code"), Program::Claude),
            (Some("codex"), Program::Codex),
            (Some("codex-cli"), Program::Codex),
            (Some("openai-codex"), Program::Codex),
            (Some("agy"), Program::Agy),
            (Some("agy-cli"), Program::Agy),
            (Some("antigravity"), Program::Agy),
            (Some("antigravity-cli"), Program::Agy),
            (Some("brew"), Program::Shell),
            (None, Program::Shell),
        ] {
            for (state, expected_status) in [
                (State::Idle, Status::Idle),
                (State::Working, Status::Running),
                (State::Done, Status::Done),
                (State::Error, Status::Failed),
                (State::Blocked, Status::Waiting),
            ] {
                let status = report(app, state);
                assert_eq!(
                    shown_state(None, Some(&status)),
                    (expected, expected_status),
                    "app={app:?} state={state:?}"
                );
            }
        }
    }

    #[test]
    fn failed_status_has_distinct_label_and_is_included_in_command_j_cycle() {
        assert_eq!(Status::Failed.label(), "Failed");
        let mut rusterm = Rusterm::new(vec![Workspace::new(
            "api",
            vec![
                Session::new("~/a", None, Program::Shell, Status::Idle),
                Session::new("~/b", None, Program::Agy, Status::Failed),
                Session::new("~/c", None, Program::Codex, Status::Waiting),
            ],
        )]);
        assert_eq!(rusterm.count(Status::Failed), 1);
        assert_eq!(rusterm.count(Status::Waiting), 1);
        rusterm.select_next_waiting();
        assert_eq!(rusterm.workspaces[0].selected, 1, "⌘J visits Failed tab");
        rusterm.select_next_waiting();
        assert_eq!(rusterm.workspaces[0].selected, 2, "⌘J visits Waiting tab");
        rusterm.select_next_waiting();
        assert_eq!(rusterm.workspaces[0].selected, 1, "⌘J wraps back to Failed");
    }

    #[test]
    fn pin_and_unpin_partition_tabs_and_track_selection() {
        let mut ws = Workspace::new(
            "api",
            vec![
                Session::new("~/a", None, Program::Shell, Status::Idle),
                Session::new("~/b", None, Program::Shell, Status::Idle),
                Session::new("~/c", None, Program::Shell, Status::Idle),
                Session::new("~/d", None, Program::Shell, Status::Idle),
            ],
        );
        ws.selected = 2; // "c"

        // Pin "d" (index 3) -> moves to index 0; selected "c" shifts from 2 -> 3.
        assert_eq!(ws.set_pinned(3, true), Some(0));
        fn names(w: &Workspace) -> Vec<(&str, bool)> {
            w.sessions.iter().map(|s| (s.name(), s.pinned)).collect()
        }
        assert_eq!(
            names(&ws),
            [("d", true), ("a", false), ("b", false), ("c", false)]
        );
        assert_eq!(ws.selected, 3);
        assert_eq!(ws.current().unwrap().name(), "c");
        assert_eq!(ws.pinned_count(), 1);

        // Pin selected "c" (index 3) -> moves to index 1; selected follows to 1.
        assert_eq!(ws.set_pinned(3, true), Some(1));
        assert_eq!(
            names(&ws),
            [("d", true), ("c", true), ("a", false), ("b", false)]
        );
        assert_eq!(ws.selected, 1);
        assert_eq!(ws.pinned_count(), 2);

        // Unpin "d" (index 0) -> moves to index 1 (start of unpinned); selected "c" shifts 1 -> 0.
        assert_eq!(ws.set_pinned(0, false), Some(1));
        assert_eq!(
            names(&ws),
            [("c", true), ("d", false), ("a", false), ("b", false)]
        );
        assert_eq!(ws.selected, 0);
        assert_eq!(ws.current().unwrap().name(), "c");
        assert_eq!(ws.pinned_count(), 1);
    }

    #[test]
    fn close_session_refuses_pinned_tabs_until_unpinned() {
        let mut app = Rusterm::new(vec![Workspace::new(
            "api",
            vec![
                Session::new("~/a", None, Program::Shell, Status::Idle),
                Session::new("~/b", None, Program::Shell, Status::Idle),
            ],
        )]);
        assert_eq!(app.set_session_pinned(0, 1, true), Some(0));
        assert!(app.close_session(0).is_none(), "pinned tab must not close");
        assert_eq!(app.workspaces[0].sessions.len(), 2);

        assert_eq!(app.set_session_pinned(0, 0, false), Some(0));
        let closed = app.close_session(0).expect("unpinned tab closes");
        assert_eq!(closed.name(), "b");
        assert_eq!(app.workspaces[0].sessions.len(), 1);
    }

    #[test]
    fn restored_normalizes_pinned_tabs_to_front_and_preserves_selection() {
        let saved = Saved {
            inactive: vec![],
            profile_index: 0,
            inspector_open: false,
            inspector_sections: Vec::new(),
            plain_terminal: false,
            active: SavedDesk {
                filter: String::new(),
                profile: Default::default(),
                selected: 0,
                workspaces: vec![SavedWorkspace {
                    worktree_layout: Default::default(),
                    name: "w".to_owned(),
                    folder: None,
                    selected: 2, // "c" (pinned)
                    pinned: false,
                    tab_sort: SortOrder::Manual,
                    features: FeatureOverrides::default(),
                    console_tab_id: None,
                    tabs: vec![
                        SavedTab {
                            auth_source: Default::default(),
                            tab_id: None,
                            folder: Some("/x/a".into()),
                            pinned: false,
                            claude_session_id: None,
                            waiting_claude_session_id: None,
                            further_waiting_session_ids: Vec::new(),
                            other_agent: None,
                            resume_pending: false,
                            own_waits: false,
                            session_name: None,
                            former_name: None,
                            named_here: false,
                            claude_name: None,
                            last_status: None,
                            task_summary: None,
                            claude_efforts: Default::default(),
                            read_only: false,
                            read_only_sessions: Default::default(),
                            features: FeatureOverrides::default(),
                        },
                        SavedTab {
                            auth_source: Default::default(),
                            tab_id: None,
                            folder: Some("/x/b".into()),
                            pinned: true,
                            claude_session_id: None,
                            waiting_claude_session_id: None,
                            further_waiting_session_ids: Vec::new(),
                            other_agent: None,
                            resume_pending: false,
                            own_waits: false,
                            session_name: None,
                            former_name: None,
                            named_here: false,
                            claude_name: None,
                            last_status: None,
                            task_summary: None,
                            claude_efforts: Default::default(),
                            read_only: false,
                            read_only_sessions: Default::default(),
                            features: FeatureOverrides::default(),
                        },
                        SavedTab {
                            auth_source: Default::default(),
                            tab_id: None,
                            folder: Some("/x/c".into()),
                            pinned: true,
                            claude_session_id: None,
                            waiting_claude_session_id: None,
                            further_waiting_session_ids: Vec::new(),
                            other_agent: None,
                            resume_pending: false,
                            own_waits: false,
                            session_name: None,
                            former_name: None,
                            named_here: false,
                            claude_name: None,
                            last_status: None,
                            task_summary: None,
                            claude_efforts: Default::default(),
                            read_only: false,
                            read_only_sessions: Default::default(),
                            features: FeatureOverrides::default(),
                        },
                    ],
                }],
                workspace_sort: SortOrder::Manual,
            },
            font_size: None,
            features: GlobalFeatureFlags::default(),
        };
        let app = Rusterm::restored(&saved, |p| p.display().to_string());
        let ws = &app.workspaces[0];
        let names: Vec<_> = ws.sessions.iter().map(|s| (s.name(), s.pinned)).collect();
        assert_eq!(names, [("b", true), ("c", true), ("a", false)]);
        assert_eq!(ws.selected, 1);
        assert_eq!(ws.current().unwrap().name(), "c");
    }

    #[test]
    fn restored_initializes_claude_program_status_summary_and_rejects_unsafe_id() {
        let saved = Saved {
            inactive: vec![],
            profile_index: 0,
            inspector_open: false,
            inspector_sections: Vec::new(),
            plain_terminal: false,
            active: SavedDesk {
                filter: String::new(),
                profile: Default::default(),
                selected: 0,
                workspaces: vec![SavedWorkspace {
                    worktree_layout: Default::default(),
                    name: "w".to_owned(),
                    folder: None,
                    selected: 0,
                    pinned: false,
                    tab_sort: SortOrder::Manual,
                    features: FeatureOverrides::default(),
                    console_tab_id: None,
                    tabs: vec![
                        SavedTab {
                            auth_source: Default::default(),
                            tab_id: None,
                            folder: Some("/x/a".into()),
                            pinned: false,
                            claude_session_id: Some("uuid-1111-aaaa".to_owned()),
                            waiting_claude_session_id: None,
                            further_waiting_session_ids: Vec::new(),
                            other_agent: None,
                            resume_pending: false,
                            own_waits: false,
                            session_name: Some("  qa:console  ".to_owned()),
                            former_name: None,
                            named_here: false,
                            claude_name: None,
                            last_status: Some("waiting".to_owned()),
                            task_summary: Some("Approve migration".to_owned()),
                            claude_efforts: Default::default(),
                            read_only: false,
                            read_only_sessions: Default::default(),
                            features: FeatureOverrides::default(),
                        },
                        SavedTab {
                            auth_source: Default::default(),
                            tab_id: None,
                            folder: Some("/x/b".into()),
                            pinned: false,
                            claude_session_id: Some("bad; rm -rf /".to_owned()),
                            waiting_claude_session_id: None,
                            further_waiting_session_ids: Vec::new(),
                            other_agent: None,
                            resume_pending: false,
                            own_waits: false,
                            session_name: Some("   ".to_owned()),
                            former_name: None,
                            named_here: false,
                            claude_name: None,
                            last_status: Some("done".to_owned()),
                            task_summary: None,
                            claude_efforts: Default::default(),
                            read_only: false,
                            read_only_sessions: Default::default(),
                            features: FeatureOverrides::default(),
                        },
                    ],
                }],
                workspace_sort: SortOrder::Manual,
            },
            font_size: None,
            features: GlobalFeatureFlags::default(),
        };
        let app = Rusterm::restored(&saved, |p| p.display().to_string());
        let tabs = &app.workspaces[0].sessions;
        assert_eq!(tabs[0].program, Program::Claude);
        assert_eq!(tabs[0].status, Status::Waiting);
        assert_eq!(tabs[0].task_summary.as_deref(), Some("Approve migration"));
        assert_eq!(tabs[0].claude_session_id.as_deref(), Some("uuid-1111-aaaa"));
        assert_eq!(tabs[0].session_name.as_deref(), Some("qa:console"));
        assert_eq!(tabs[0].display_name(), "qa:console");
        assert!(tabs[0].restored_status_pending);

        // Unsafe claude_session_id is discarded on restore, while valid status survives.
        assert_eq!(tabs[1].program, Program::Shell);
        assert_eq!(tabs[1].status, Status::Done);
        assert_eq!(tabs[1].claude_session_id, None);
        assert_eq!(tabs[1].session_name, None);
        assert_eq!(tabs[1].display_name(), "b");
    }

    #[test]
    fn rule_7_agy_read_only_binds_to_first_conversation_and_not_hand_started_one() {
        let mut tab = Session::new("~", None, Program::Agy, Status::Idle);
        tab.read_only = true;
        tab.read_only_launch = true;
        let report = ProgramStatus {
            state: crate::terminal::State::Working,
            app: Some("agy".to_owned()),
            kind: None,
            title: None,
            message: None,
            progress: None,
            subtasks: 0,
            job: None,
        };

        tab.see_agent(
            None,
            Some(&report),
            &agy_scan::Look::Conversation("ro-a1".to_owned()),
        );
        assert!(!tab.read_only_launch);
        assert!(tab.read_only);
        assert!(tab.is_agy_read_only("ro-a1"));

        tab.see_agent(None, Some(&report), &agy_scan::Look::Fresh);
        assert!(!tab.read_only);
        assert!(tab.is_agy_read_only("ro-a1"));

        tab.see_agent(
            None,
            Some(&report),
            &agy_scan::Look::Conversation("hand-a2".to_owned()),
        );
        assert!(!tab.read_only);
        assert!(!tab.is_agy_read_only("hand-a2"));
        assert!(tab.is_agy_read_only("ro-a1"));
    }

    #[test]
    fn codex_read_only_launch_clears_when_returning_to_shell() {
        let mut tab = Session::new("~", None, Program::Shell, Status::Idle);
        tab.read_only = true;
        tab.read_only_launch = true;
        tab.read_only_agent = Some(agent_catalog::AgentKind::Codex);

        let snap = |program: Program| SessionUpdate {
            exit: None,
            program,
            status: Status::Idle,
            block_kind: None,
            task_title: None,
            task_message: None,
            task_summary: None,
            progress: None,
            subtasks: 0,
            claude_session_id: None,
            session_name: None,
            restored_status_pending: false,
            reported: false,
        };
        let now = Instant::now();
        snap(Program::Codex).show_in(&mut tab, now);
        assert!(tab.read_only);
        assert!(tab.read_only_launch);
        assert!(tab.read_only_saw_agent);

        // Codex exits back to shell -> next hand-started agent must NOT inherit read_only.
        snap(Program::Shell).show_in(&mut tab, now);
        assert!(!tab.read_only);
        assert!(!tab.read_only_launch);
        assert!(tab.read_only_agent.is_none());
    }

    #[test]
    fn resume_pending_preserves_restored_claude_state_until_confirmed_then_clears_on_exit() {
        let mut s = Session::new("/x/a", None, Program::Claude, Status::Waiting);
        s.live = Some(7);
        s.claude_session_id = Some("uuid-resume-1".to_owned());
        s.session_name = Some("qa:console".to_owned());
        s.task_summary = Some("Waiting on user".to_owned());
        s.resume_pending = true;
        s.restored_status_pending = true;

        let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![s])]);

        // 1. Early shell prompt wake before Claude boots: must NOT wipe restored state or session_name.
        assert!(!rusterm.is_outdated(7, None, None, None));
        rusterm.session_changed(7, None, None, None, false);
        let tab = &rusterm.workspaces[0].sessions[0];
        assert_eq!(tab.claude_session_id.as_deref(), Some("uuid-resume-1"));
        assert_eq!(tab.session_name.as_deref(), Some("qa:console"));
        assert_eq!(tab.program, Program::Claude);
        assert_eq!(tab.status, Status::Waiting);
        assert_eq!(tab.task_summary.as_deref(), Some("Waiting on user"));
        assert!(tab.resume_pending);

        // 2. Claude writes <pid>.json -> clears resume_pending, keeps restored status & session_name
        //    until live OSC 7501 or /rename arrives.
        let resumed_info = ClaudeSessionInfo {
            id: "uuid-resume-1".to_owned(),
            name: None,
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        };
        assert!(rusterm.is_outdated(7, None, None, Some(&resumed_info)));
        rusterm.session_changed(7, None, None, Some(&resumed_info), false);
        let tab = &rusterm.workspaces[0].sessions[0];
        assert!(!tab.resume_pending);
        assert_eq!(tab.claude_session_id.as_deref(), Some("uuid-resume-1"));
        assert_eq!(tab.session_name.as_deref(), Some("qa:console"));
        assert_eq!(tab.status, Status::Waiting);

        // 2b. Live `/rename` updates session_name immediately.
        let renamed_info = ClaudeSessionInfo {
            id: "uuid-resume-1".to_owned(),
            name: Some("qa:billing".to_owned()),
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        };
        assert!(rusterm.is_outdated(7, None, None, Some(&renamed_info)));
        rusterm.session_changed(7, None, None, Some(&renamed_info), false);
        let tab = &rusterm.workspaces[0].sessions[0];
        assert_eq!(tab.session_name.as_deref(), Some("qa:billing"));
        assert_eq!(tab.display_name(), "qa:billing");

        // 3. Live OSC 7501 arrives -> supersedes restored status and summary.
        let working = ProgramStatus {
            state: State::Working,
            app: Some("claude-code".to_owned()),
            kind: None,
            title: Some("Running tests".to_owned()),
            message: None,
            progress: None,
            subtasks: 0,
            job: None,
        };
        assert!(rusterm.is_outdated(7, None, Some(&working), Some(&renamed_info)));
        rusterm.session_changed(7, None, Some(&working), Some(&renamed_info), false);
        let tab = &rusterm.workspaces[0].sessions[0];
        assert_eq!(tab.program, Program::Claude);
        assert_eq!(tab.status, Status::Running);
        assert_eq!(tab.task_summary.as_deref(), Some("Running tests"));
        assert_eq!(tab.session_name.as_deref(), Some("qa:billing"));
        assert!(!tab.restored_status_pending);

        // 4. User exits Claude back to shell prompt (no <pid>.json, no OSC 7501) ->
        //    clears claude_session_id and session_name so next launch will not auto-resume.
        assert!(rusterm.is_outdated(7, None, None, None));
        rusterm.session_changed(7, None, None, None, false);
        let tab = &rusterm.workspaces[0].sessions[0];
        assert_eq!(tab.program, Program::Shell);
        assert_eq!(tab.status, Status::Idle);
        assert_eq!(tab.task_summary, None);
        assert_eq!(tab.claude_session_id, None);
        assert_eq!(tab.session_name, None);
        assert_eq!(tab.display_name(), "a");
    }

    #[test]
    fn tab_sort_by_name_uses_display_name_with_natural_order() {
        let mut s1 = Session::new("~/ws/repo-z", None, Program::Claude, Status::Running);
        s1.session_name = Some("qa:task-10".to_owned());
        let mut s2 = Session::new("~/ws/repo-a", None, Program::Claude, Status::Running);
        s2.session_name = Some("qa:task-2".to_owned());
        let s3 = Session::new("~/ws/qa:task-1", None, Program::Shell, Status::Idle);

        let mut ws = Workspace::new("w", vec![s1, s2, s3]);
        ws.tab_sort = SortOrder::Name;
        ws.apply_tab_sort();
        let ordered: Vec<_> = ws.sessions.iter().map(Session::display_name).collect();
        assert_eq!(ordered, ["qa:task-1", "qa:task-2", "qa:task-10"]);
    }

    #[test]
    fn strict_pin_partition_and_sort_for_tabs_keep_pinned_manual_and_track_selection() {
        let tab = |name: &str, status: Status| {
            Session::new(&format!("~/ws/{name}"), None, Program::Claude, status)
        };
        let mut app = Rusterm::new(vec![Workspace::new(
            "test-platform",
            vec![
                tab("test-platform", Status::Idle),
                tab("qa-111-1.71.2", Status::Done),
                tab("qa-10", Status::Running),
                tab("qa-5", Status::Waiting),
                tab("qa-9", Status::Failed),
            ],
        )]);
        // Pin "test-platform" (0) and "qa-111-1.71.2" (1); select "qa-10" (2).
        app.set_session_pinned(0, 0, true);
        app.set_session_pinned(0, 1, true);
        app.select_session(2); // "qa-10"
        assert_eq!(app.workspaces[0].pinned_count(), 2);

        fn names(app: &Rusterm) -> Vec<&str> {
            app.workspaces[0]
                .sessions
                .iter()
                .map(|s| s.name())
                .collect()
        }

        // Pinned zone moves stay inside 0..2; unpinned moves stay inside 2..5.
        assert!(
            !app.move_session(0, 1, 1),
            "pinned cannot cross into unpinned"
        );
        assert!(
            !app.move_session(0, 2, -1),
            "unpinned cannot cross into pinned"
        );
        assert!(app.move_session(0, 0, 1), "pinned moves within pinned zone");
        assert_eq!(
            names(&app),
            ["qa-111-1.71.2", "test-platform", "qa-10", "qa-5", "qa-9"]
        );

        // Name sort sorts ONLY unpinned naturally; pinned order stays manual; selection follows "qa-10".
        app.set_tab_sort(0, SortOrder::Name);
        assert_eq!(
            names(&app),
            ["qa-111-1.71.2", "test-platform", "qa-5", "qa-9", "qa-10"]
        );
        assert_eq!(app.workspaces[0].current().unwrap().name(), "qa-10");
        assert_eq!(app.workspaces[0].selected, 4);

        // Status sort orders Failed > Waiting > Running in unpinned; pinned untouched.
        app.set_tab_sort(0, SortOrder::Status);
        assert_eq!(
            names(&app),
            ["qa-111-1.71.2", "test-platform", "qa-9", "qa-5", "qa-10"]
        );
        assert_eq!(app.workspaces[0].current().unwrap().name(), "qa-10");

        // Moving an unpinned tab while sorted switches tab_sort back to Manual.
        assert!(app.move_session(0, 4, -1));
        assert_eq!(app.workspaces[0].tab_sort, SortOrder::Manual);
        assert_eq!(
            names(&app),
            ["qa-111-1.71.2", "test-platform", "qa-9", "qa-10", "qa-5"]
        );

        // Moving a pinned tab does NOT reset unpinned tab_sort.
        app.set_tab_sort(0, SortOrder::Name);
        assert!(app.move_session(0, 1, -1));
        assert_eq!(app.workspaces[0].tab_sort, SortOrder::Name);
        assert_eq!(
            names(&app),
            ["test-platform", "qa-111-1.71.2", "qa-5", "qa-9", "qa-10"]
        );
    }

    #[test]
    fn strict_pin_partition_and_sort_for_workspaces_protect_pinned_and_track_recent() {
        let mut app = Rusterm::new(vec![
            Workspace::new("qa-10", vec![session(Status::Idle)]),
            Workspace::new("devops", vec![session(Status::Done)]),
            Workspace::new("qa-2", vec![session(Status::Waiting)]),
            Workspace::new("qa-1", vec![session(Status::Failed)]),
        ]);
        fn names(app: &Rusterm) -> Vec<&str> {
            app.workspaces.iter().map(|w| w.name.as_str()).collect()
        }

        // Pin "devops" (index 1) -> moves to index 0; cannot be closed while pinned.
        assert_eq!(app.set_workspace_pinned(1, true), Some(0));
        assert_eq!(names(&app), ["devops", "qa-10", "qa-2", "qa-1"]);
        assert_eq!(app.pinned_workspace_count(), 1);
        assert_eq!(app.selected, 1); // "qa-10"
        assert!(app.close_workspace(0).is_empty());
        assert_eq!(app.workspaces.len(), 4);

        // Cannot cross pin boundary.
        assert!(!app.move_workspace(0, 1));
        assert!(!app.move_workspace(1, -1));

        // Sort by Status -> Failed ("qa-1") > Waiting ("qa-2") > Idle ("qa-10"), pinned "devops" stays at 0.
        app.set_workspace_sort(SortOrder::Status);
        assert_eq!(names(&app), ["devops", "qa-1", "qa-2", "qa-10"]);
        assert_eq!(app.current().unwrap().name, "qa-10");

        // Sort by Name -> natural order in unpinned zone.
        app.set_workspace_sort(SortOrder::Name);
        assert_eq!(names(&app), ["devops", "qa-1", "qa-2", "qa-10"]);

        // Sort by Recent -> selecting "qa-2" bumps it to top of unpinned zone (index 1).
        app.set_workspace_sort(SortOrder::Recent);
        app.select_workspace(2); // "qa-2"
        assert_eq!(names(&app), ["devops", "qa-2", "qa-1", "qa-10"]);
        assert_eq!(app.selected, 1);
        assert_eq!(app.current().unwrap().name, "qa-2");

        // Manual move in unpinned zone switches workspace_sort back to Manual.
        assert!(app.move_workspace(1, 1));
        assert_eq!(app.workspace_sort, SortOrder::Manual);
        assert_eq!(names(&app), ["devops", "qa-1", "qa-2", "qa-10"]);

        // Unpinning allows closing.
        assert_eq!(app.set_workspace_pinned(0, false), Some(0));
        assert_eq!(app.pinned_workspace_count(), 0);
        app.close_workspace(0);
        assert_eq!(names(&app), ["qa-1", "qa-2", "qa-10"]);
    }

    #[test]
    fn reattach_from_daemon_without_layout_groups_sessions_by_workspace() {
        let sock = PathBuf::from(format!(
            "/tmp/hg-reattach-nolayout-{}.sock",
            std::process::id()
        ));
        let server = daemon::DaemonServer::start(&sock).unwrap();
        let client = Arc::new(DaemonClient::connect(&sock).unwrap());
        let mut opts = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", "echo hi; read x"])
            .env("PATH", "/usr/bin:/bin");
        opts.alone();
        let req = daemon::SpawnSessionRequest::from_options("ws-one".into(), opts, true);
        let _s = client.spawn_session(req).unwrap();

        let status = client.status().unwrap();
        assert!(status.layout.is_none());

        let weave_app = live_app_auto_daemon(
            || {},
            || Err("should not spawn".into()),
            Clipboard::memory(),
            None,
            Arc::new(notify::NoopNotifier),
            sock.clone(),
        );
        let rt = Runtime::new(weave_app).unwrap();
        assert!(rt.dom().by_id("rustermd-badge").is_some());
        assert!(rt.dom().by_id("workspace-0").is_some());
        drop(rt);

        client.shutdown().unwrap();
        server.join();
    }

    /// Every value the file keeps, at each level, comes back from a restore
    /// and is written back unchanged. A value added to `Saved` must be added
    /// here too, or this test does not cover it.
    #[test]
    fn every_saved_setting_is_restored_and_written_back_unchanged() {
        let saved: Saved = serde_json::from_value(serde_json::json!({
            "selected": 0,
            "font_size": 15.0,
            "workspace_sort": "name",
            "inspector_open": true,
            "features": { "auto_nudge": true },
            "workspaces": [
                {
                    "name": "alpha",
                    "folder": "/work/alpha",
                    "selected": 1,
                    "pinned": true,
                    "tab_sort": "name",
                    "features": { "auto_nudge": "on" },
                    "tabs": [
                        {
                            "tab_id": "00000000-0000-4000-8000-00000000000a",
                            "folder": "/work/alpha",
                            "pinned": true,
                            "session_name": "Build room",
                            "last_status": "waiting",
                            "task_summary": "Checking the build",
                            "other_agent": {
                                "kind": "agy",
                                "session_id": "11111111-2222-3333-4444-555555555555"
                            },
                            "features": { "auto_nudge": "off" }
                        },
                        {
                            "tab_id": "00000000-0000-4000-8000-00000000000b",
                            "folder": "/work/beta"
                        }
                    ]
                },
                {
                    "name": "beta",
                    "folder": "/work/beta",
                    "selected": 0,
                    "tabs": [
                        { "tab_id": "00000000-0000-4000-8000-00000000000c", "folder": "/work/beta" }
                    ]
                }
            ]
        }))
        .unwrap();

        let rusterm = Rusterm::restored(&saved, |path| path.display().to_string());

        assert_eq!(rusterm.saved(), saved);
    }

    #[test]
    fn three_tier_auto_nudge_inheritance_matrix_and_persistence() {
        let mut app = rusterm();
        // Default: Global=false, WS=Inherit, Tab=Inherit -> (false, Global)
        assert_eq!(
            app.resolve_auto_nudge(0, 0),
            (false, AutoNudgeSource::Global)
        );

        for global in [false, true] {
            app.features.auto_nudge = global;
            for ws_flag in [FeatureFlag::Inherit, FeatureFlag::On, FeatureFlag::Off] {
                app.workspaces[0].features.auto_nudge = ws_flag;
                for tab_flag in [FeatureFlag::Inherit, FeatureFlag::On, FeatureFlag::Off] {
                    app.workspaces[0].sessions[0].features.auto_nudge = tab_flag;
                    let (eff, src) = app.resolve_auto_nudge(0, 0);
                    let expected_eff = tab_flag.resolve(ws_flag.resolve(global));
                    let expected_src = if !tab_flag.is_inherit() {
                        AutoNudgeSource::Tab
                    } else if !ws_flag.is_inherit() {
                        AutoNudgeSource::Workspace
                    } else {
                        AutoNudgeSource::Global
                    };
                    assert_eq!(
                        (eff, src),
                        (expected_eff, expected_src),
                        "global={global}, ws={ws_flag:?}, tab={tab_flag:?}"
                    );
                }
            }
        }

        // Round-trip save & restore preserves all 3 tiers.
        app.features.auto_nudge = true;
        app.workspaces[0].features.auto_nudge = FeatureFlag::Off;
        app.workspaces[0].sessions[0].features.auto_nudge = FeatureFlag::On;
        let saved = app.saved();
        let restored = Rusterm::restored(&saved, |p| p.display().to_string());
        assert!(restored.features.auto_nudge);
        assert_eq!(restored.workspaces[0].features.auto_nudge, FeatureFlag::Off);
        assert_eq!(
            restored.workspaces[0].sessions[0].features.auto_nudge,
            FeatureFlag::On
        );
        assert_eq!(
            restored.resolve_auto_nudge(0, 0),
            (true, AutoNudgeSource::Tab)
        );
    }

    #[test]
    fn app_and_tab_settings_dialogs_open_and_toggle_flags() {
        let mut rt = Runtime::new(app(|| {}, inspecting(rusterm()))).unwrap();
        // Open App Settings via sidebar Settings button.
        rt.activate("app-settings-button").unwrap();
        assert!(rt.dom().by_id("app-settings-dialog").is_some());
        rt.activate("app-auto-nudge-on").unwrap();
        rt.activate("app-settings-close").unwrap();
        assert!(rt.dom().by_id("app-settings-dialog").is_none());

        // Open Tab Settings via the Auto-Ask pill of the Inspector.
        rt.activate("info-auto-nudge").unwrap();
        assert!(rt.dom().by_id("tab-settings-dialog").is_some());
        assert!(rt.dom().by_id("tab-settings-session-title").is_some());
        rt.activate("tab-auto-nudge-off").unwrap();
        rt.activate("tab-settings-close").unwrap();
        assert!(rt.dom().by_id("tab-settings-dialog").is_none());
    }

    #[test]
    fn control_helpers_and_cmd_copy_paste_shortcuts_cover_edge_branches() {
        // `status_str` and `exit_json` all variants.
        assert_eq!(status_str(Status::Running), "running");
        assert_eq!(status_str(Status::Waiting), "waiting");
        assert_eq!(status_str(Status::Failed), "failed");
        assert_eq!(status_str(Status::Done), "done");
        assert_eq!(status_str(Status::Idle), "idle");
        assert_eq!(exit_json(None), serde_json::Value::Null);
        assert_eq!(
            exit_json(Some(ExitStatus::Code(2))),
            serde_json::json!({"code": 2})
        );
        assert_eq!(
            exit_json(Some(ExitStatus::Signal(9))),
            serde_json::json!({"signal": 9})
        );

        // `expand_dir_path` all branches (empty, ~, ~/sub, missing HOME, relative with/without base).
        assert!(expand_dir_path("   ", None, None).is_err());
        assert!(expand_dir_path("~", None, None).is_err());
        assert!(expand_dir_path("~/a", None, None).is_err());
        assert!(expand_dir_path("rel", None, None).is_err());
        assert_eq!(
            expand_dir_path("~", Some(Path::new("/tmp")), None).unwrap(),
            std::fs::canonicalize("/tmp").unwrap()
        );
        let rel = expand_dir_path("sub", None, Some(Path::new("/tmp")));
        // `/tmp/sub` doesn't exist -> returns error after joining relative_base.
        assert!(rel.is_err());

        // `Cmd+C` and `Cmd+V` shortcuts on a live-backed Harness invoke live.copy() / live.paste().
        let mut harness = weave_desktop::testing::Harness::open(900., 600., |wake| {
            live_app(
                move || wake.wake(),
                || {
                    let mut opts =
                        SpawnOptions::new("/bin/sh", "/tmp").env("PATH", "/usr/bin:/bin");
                    opts.alone();
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
            )
        });
        harness.draw();
        let cmd = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        harness
            .runtime_mut()
            .shortcut(&KeyPress::new(Key::Character("c".into()), cmd))
            .unwrap();
        harness
            .runtime_mut()
            .shortcut(&KeyPress::new(Key::Character("v".into()), cmd))
            .unwrap();
        // Open search bar (Cmd+F), open a new tab (Cmd+T) to transfer search query across tabs,
        // and press Escape to close the search bar.
        harness
            .runtime_mut()
            .shortcut(&KeyPress::new(Key::Character("f".into()), cmd))
            .unwrap();
        harness.draw();
        harness
            .runtime_mut()
            .shortcut(&KeyPress::new(Key::Character("t".into()), cmd))
            .unwrap();
        harness.draw();
        harness
            .runtime_mut()
            .shortcut(&KeyPress::new(Key::Escape, Modifiers::default()))
            .unwrap();
        harness.draw();

        // `SortOrder::Recent` workspace comparison tie-break.
        let mut w1 = Workspace::new(
            "w1",
            vec![Session::new("/tmp", None, Program::Shell, Status::Idle)],
        );
        let mut w2 = Workspace::new(
            "w2",
            vec![Session::new("/tmp", None, Program::Shell, Status::Idle)],
        );
        w1.last_active_seq = 5;
        w2.last_active_seq = 10;
        let mut sorted_app = Rusterm::new(vec![w1, w2]);
        sorted_app.workspace_sort = SortOrder::Recent;
        sorted_app.apply_workspace_sort();
        assert_eq!(sorted_app.workspaces[0].name, "w2");

        // `resolve_closed_tab_workspace` covers folder+name, folder-only, name-only, and fallback.
        let mut ws_a = Workspace::new(
            "alpha",
            vec![Session::new("/tmp/a", None, Program::Shell, Status::Idle)],
        );
        ws_a.folder = Some(PathBuf::from("/tmp/a"));
        let mut ws_b = Workspace::new(
            "beta",
            vec![Session::new("/tmp/b", None, Program::Shell, Status::Idle)],
        );
        ws_b.folder = Some(PathBuf::from("/tmp/b"));
        let mut h = Rusterm::new(vec![ws_a, ws_b]);
        h.selected = 1;
        let mk_closed = |name: &str, folder: Option<&str>| ClosedTab {
            workspace_name: name.into(),
            workspace_folder: folder.map(PathBuf::from),
            tab_index: 0,
            session: Session::new("/tmp/a", None, Program::Shell, Status::Idle),
            closed_at: Instant::now(),
        };
        assert_eq!(
            resolve_closed_tab_workspace(&h, &mk_closed("alpha", Some("/tmp/a"))),
            0
        );
        assert_eq!(
            resolve_closed_tab_workspace(&h, &mk_closed("renamed", Some("/tmp/a"))),
            0
        );
        assert_eq!(
            resolve_closed_tab_workspace(&h, &mk_closed("alpha", Some("/tmp/gone"))),
            0
        );
        assert_eq!(
            resolve_closed_tab_workspace(&h, &mk_closed("gone", None)),
            1
        );

        // View badges: `BlockKind::Question`, standalone `progress: Some(75)`, `1 active cmd`,
        // and `workspace-menu-move-down` action (`move_workspace_at`).
        let mut s = Session::new("~/dev/a", Some("main"), Program::Claude, Status::Waiting);
        s.live = Some(0);
        s.block_kind = Some(BlockKind::Question);
        s.progress = Some(75);
        s.task_summary = None;
        let mut app_badges = Rusterm::new(vec![
            Workspace::new("ws0", vec![s]),
            Workspace::new(
                "ws1",
                vec![Session::new("~/dev/b", None, Program::Shell, Status::Idle)],
            ),
        ]);
        app_badges.telemetry = Some(TelemetrySnapshot {
            sessions: vec![rush_bridge::SessionTelemetry {
                id: "0".into(),
                active_cmds: 1,
                total_calls: 2,
                debug_trace: false,
            }],
            ..Default::default()
        });
        app_badges.workspace_menu = Some(WorkspaceContextMenu {
            index: 0,
            position: (100., 100.),
        });
        app_badges.tab_list = true;
        app_badges.workspaces[0].sessions[0].reported = true;
        let mut rt = Runtime::new(app(|| {}, inspecting(app_badges))).unwrap();
        assert!(rt.dom().by_id("osc7501-kind").is_some());
        assert!(rt.dom().by_id("osc7501-progress").is_some());
        assert!(rt.dom().by_id("info-active-cmds").is_some());
        rt.activate("workspace-menu-move-down").unwrap();

        // Sample-mode Workspace Settings confirm with an invalid folder hits the sync error branch.
        let mut rt2 = Runtime::new(app(|| {}, rusterm())).unwrap();
        rt2.activate("rename-workspace").unwrap();
        rt2.dispatch(surface_app::Event::Text(
            "/nonexistent-rusterm-folder-xyz".into(),
        ))
        .unwrap();
        rt2.activate("workspace-settings-dialog-confirm").unwrap();
        assert!(rt2.dom().by_id("workspace-settings-dialog").is_some());
    }

    /// A window that loses the daemon, or stops all, must not clear the Claude
    /// id of a tab: its shell ends with the daemon, and that is not Claude
    /// ending. A shell that ends for another reason still clears it.
    #[test]
    fn a_stop_or_a_lost_daemon_keeps_the_claude_id() {
        let mut s = Session::new("/x/keep", None, Program::Shell, Status::Idle);
        s.live = Some(3);
        s.claude_session_id = Some("uuid-keep-1".to_owned());
        s.session_name = Some("keep".to_owned());
        let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![s])]);

        // The shell ended and nothing is known, while the window keeps going.
        rusterm.session_changed(3, None, None, None, true);
        let tab = &rusterm.workspaces[0].sessions[0];
        assert_eq!(tab.claude_session_id.as_deref(), Some("uuid-keep-1"));
        assert_eq!(tab.session_name.as_deref(), Some("keep"));

        rusterm.session_changed(3, Some(ExitStatus::Signal(1)), None, None, true);
        assert_eq!(
            rusterm.workspaces[0].sessions[0]
                .claude_session_id
                .as_deref(),
            Some("uuid-keep-1")
        );

        // Without the guard the same update clears the id.
        rusterm.session_changed(3, None, None, None, false);
        assert_eq!(rusterm.workspaces[0].sessions[0].claude_session_id, None);
    }

    /// The Claude id of a tab goes from detection to `workspaces.json`, stays
    /// there through a stop of the daemon, and after the restart
    /// `claude --resume <id>` is written to the tab exactly once.
    #[test]
    fn claude_id_is_saved_through_a_daemon_stop_and_resumed_once() {
        saved_stopped_and_resumed_once(
            "hg-e2e-claude",
            "44444444-aaaa-4bbb-8ccc-000000000004",
            false,
        );
    }

    /// As above with a transcript that was written just before the restart:
    /// the window types the resume after it has watched it.
    #[test]
    fn a_conversation_that_was_just_saved_is_resumed_after_the_watch() {
        saved_stopped_and_resumed_once(
            "hg-e2e-recent",
            "44444444-aaaa-4bbb-8ccc-000000000005",
            true,
        );
    }

    fn saved_stopped_and_resumed_once(name: &str, id: &str, recent: bool) {
        use crate::claude_session;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let base = PathBuf::from(format!("/tmp/{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let claude_dir = base.join("sessions");
        let bin = base.join("bin");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        // A fake `claude` that writes its arguments to a log.
        let log = base.join("claude.log");
        let fake = bin.join("claude");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = base.join("workspaces.json");
        let sock = base.join("rustermd.sock");
        claude_session::set_test_sessions_dir(Some(claude_dir.clone()));

        fn shell(bin: PathBuf) -> impl Fn() -> Result<crate::Launch, String> + 'static {
            move || {
                let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
                opts.alone();
                Ok(crate::Launch {
                    options: opts,
                    fallback: false,
                })
            }
        }
        let window = |file: &PathBuf, sock: &PathBuf, bin: &PathBuf| {
            let (file, sock, launch) = (file.clone(), sock.clone(), shell(bin.clone()));
            move |wake: weave_desktop::testing::TestWake| {
                let control = sock.with_file_name("ctl.sock");
                live_app_with_daemon_and_control(
                    move || wake.wake(),
                    launch,
                    surface_platform::Clipboard::memory(),
                    Some(file),
                    Arc::new(notify::NoopNotifier),
                    sock,
                    Some(control),
                )
            }
        };

        // First run: the window starts its tab, and Claude starts in it.
        let server = daemon::DaemonServer::start(&sock).expect("daemon start");
        let poke = DaemonClient::connect(&sock).expect("daemon connect");
        let mut first =
            weave_desktop::testing::Harness::open(900., 600., window(&file, &sock, &bin));
        let started = Instant::now();
        let (tab, pid) = loop {
            let found = poke.status().ok().and_then(|s| {
                s.sessions
                    .into_iter()
                    .find_map(|i| i.pid.map(|p| (i.id, p)))
            });
            if let Some(found) = found {
                break found;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "the window started no tab"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        std::fs::write(
            claude_dir.join(format!("{pid}.json")),
            format!(r#"{{"sessionId":"{id}","name":"e2e"}}"#),
        )
        .unwrap();
        first.wait(
            "the Claude id in workspaces.json",
            std::time::Duration::from_secs(10),
            |_| {
                // Output makes the window look again: a new prompt is output.
                let _ = poke.write_user(tab, b"\r");
                std::fs::read_to_string(&file).is_ok_and(|text| text.contains(id))
            },
        );

        // The daemon stops, and Claude's file goes with its shell.
        poke.shutdown().expect("daemon shutdown");
        std::fs::remove_file(claude_dir.join(format!("{pid}.json"))).unwrap();
        let until = Instant::now() + std::time::Duration::from_secs(3);
        while Instant::now() < until {
            let _ = first.take_wake(std::time::Duration::from_millis(100));
        }
        assert!(
            std::fs::read_to_string(&file).unwrap().contains(id),
            "stopping the daemon cleared the Claude id in workspaces.json"
        );
        drop(first);
        server.join();
        let _ = std::fs::remove_file(&sock);

        // The restart: the saved tab is started, and resumed once.
        if recent {
            let project = base.join("projects/-p");
            std::fs::create_dir_all(&project).unwrap();
            let said = "{\"type\":\"user\"}\n";
            std::fs::write(project.join(format!("{id}.jsonl")), said).unwrap();
        }
        let restarted = Instant::now();
        let server = daemon::DaemonServer::start(&sock).expect("daemon restart");
        let second = weave_desktop::testing::Harness::open(900., 600., window(&file, &sock, &bin));
        let resume = format!("--resume {id}");
        let mut second = second;
        second.wait(
            "the resume of the saved Claude session",
            std::time::Duration::from_secs(10),
            |_| std::fs::read_to_string(&log).is_ok_and(|t| t.contains(&resume)),
        );
        if recent {
            assert!(restarted.elapsed() >= crate::resume_guard::WATCH);
        }
        let until = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < until {
            let _ = second.take_wake(std::time::Duration::from_millis(100));
        }
        let lines = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            lines.lines().collect::<Vec<_>>(),
            vec![resume.as_str()],
            "claude is not resumed exactly once"
        );
        assert!(std::fs::read_to_string(&file).unwrap().contains(id));

        drop(second);
        let _ = DaemonClient::connect(&sock).map(|c| c.shutdown());
        server.join();
        claude_session::set_test_sessions_dir(None);
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod no_claude_tests {
    use super::*;

    fn after_a_look_that_finds_no_claude(id: Option<&str>) -> Session {
        let mut session = Session::new("~", None, Program::Shell, Status::Idle);
        session.live = Some(1);
        session.claude_session_id = id.map(str::to_owned);
        session.session_name = Some("Build room".to_owned());
        let mut rusterm = Rusterm::new(vec![Workspace::new("home", vec![session])]);
        rusterm.session_changed(1, None, None, None, false);
        rusterm.workspaces[0].sessions[0].clone()
    }

    /// A first look tells every tab without Claude, also one that had none.
    #[test]
    fn a_tab_that_holds_no_conversation_keeps_its_name() {
        let tab = after_a_look_that_finds_no_claude(None);
        assert_eq!(tab.session_name.as_deref(), Some("Build room"));
    }

    #[test]
    fn a_tab_whose_conversation_ended_loses_id_and_name() {
        let tab = after_a_look_that_finds_no_claude(Some("conversation-1"));
        assert_eq!((tab.claude_session_id, tab.session_name), (None, None));
    }
}
