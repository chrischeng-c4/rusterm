//! `rustermd`: background PTY & session owner over a `0600` Unix domain socket
//! (`/tmp/rusterm-pty-<uid>.sock`, overridable via `RUSTERM_PTY_SOCKET`).
//!
//! `rustermd` owns all PTY master FDs, `Terminal` screen/scrollback state,
//! OSC 7501 status tracking, `user_input_seq`, and `RushBridge` supervision so
//! `Rusterm.app` can detach, upgrade, or restart with zero `SIGHUP` and seamless
//! re-attach.
//!
//! Shared [`DaemonState`] exposes an `Arc<DaemonState>` extension boundary
//! (`list_sessions`, `get_transport`, `status_notifier` `Condvar`, and
//! `add_event_listener`) so Control Plane (`#34`) and auto-nudge (`#36`) plug
//! directly into `rustermd`.

use crate::names::{CLI, DAEMON};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::live::SessionId;
use crate::rush_bridge::{self, RushBridge, RushDirs, TelemetrySnapshot};
use crate::terminal::{
    DefaultColors, ExitStatus, Position, ProgramStatus, Prompt, SearchMatch, Snapshot,
    SpawnOptions, Terminal,
};
use crate::transport::{self, InProcessTransport, SessionTransport};
use crate::{folder, git_head, look, wake};

/// Wire protocol version negotiated by the `Hello` handshake.
pub const DAEMON_PROTOCOL_VERSION: u32 = 2;

/// Minimum interval between status notifications per session.
const STATUS_INTERVAL: Duration = Duration::from_millis(100);
/// Write timeout for subscriber push sockets so a stalled GUI never blocks `rustermd`.
const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the programs get to end when all tabs are stopped, before they
/// are killed. Claude needs about two seconds to save. A tab that is closed
/// alone keeps the shorter time of its terminal. The window that waits for a
/// stop gives up after 30 seconds.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// The longest a stop of all tabs may take. A program that cannot be reaped,
/// for example one in an uninterruptible wait, would keep the daemon and its
/// socket for ever.
pub const STOP_LIMIT: Duration = STOP_GRACE.saturating_add(Duration::from_secs(10));
/// Read/write timeout for synchronous RPC connections.
const RPC_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// How much of an answer the socket takes before the reader has read any of it.
/// A screen of 200x60 is about 900 KB, and with the 8 KB that macOS gives by
/// itself, each piece waits until the reader and this end had the processor. It
/// is a limit and takes no memory by itself.
const ANSWER_ROOM: libc::c_int = 2 * 1024 * 1024;
/// How long the accept loop leaves its socket alone after an error, such as no
/// more open files. macOS drops one waiting connection at each such try, so the
/// others are kept longer this way.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Resolves the PTY daemon UDS socket path using `override_env` when non-empty,
/// falling back to `/tmp/rusterm-pty-<euid>.sock`.
pub fn resolve_pty_socket_path(override_env: Option<&OsStr>) -> PathBuf {
    if let Some(path) = override_env.filter(|v| !v.is_empty()) {
        return PathBuf::from(path);
    }
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/{}-pty-{uid}.sock", crate::instance_name()))
}

/// Returns the PTY daemon UDS socket path for this user (honoring
/// `RUSTERM_PTY_SOCKET` when set and non-empty).
pub fn default_pty_socket_path() -> PathBuf {
    let path =
        resolve_pty_socket_path(std::env::var_os(crate::names::var!("PTY_SOCKET")).as_deref());
    crate::instance_socket(path, "pty")
}

/// Serializable representation of [`SpawnOptions`] sent over the daemon socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSpawnOptions {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    /// What the tab must not inherit from the daemon. An older one ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_remove: Vec<String>,
    pub inherit_env: bool,
    pub columns: u16,
    pub rows: u16,
    pub scrollback: usize,
    pub colors: Option<DefaultColors>,
    pub hangup_grace_ms: u64,
}

impl From<&SpawnOptions> for WireSpawnOptions {
    fn from(opts: &SpawnOptions) -> Self {
        Self {
            program: opts.program.clone(),
            args: opts
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            cwd: opts.cwd.clone(),
            env: opts
                .env
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
            env_remove: opts
                .env_remove
                .iter()
                .map(|name| name.to_string_lossy().into_owned())
                .collect(),
            inherit_env: opts.inherit_env,
            columns: opts.columns,
            rows: opts.rows,
            scrollback: opts.scrollback,
            colors: opts.colors,
            hangup_grace_ms: opts.hangup_grace.as_millis().min(u128::from(u64::MAX)) as u64,
        }
    }
}

impl WireSpawnOptions {
    pub fn into_spawn_options(self) -> SpawnOptions {
        SpawnOptions {
            program: self.program,
            args: self.args.into_iter().map(OsString::from).collect(),
            cwd: self.cwd,
            env: self
                .env
                .into_iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect(),
            env_remove: self.env_remove.into_iter().map(OsString::from).collect(),
            inherit_env: self.inherit_env,
            columns: self.columns,
            rows: self.rows,
            scrollback: self.scrollback,
            colors: self.colors,
            hangup_grace: Duration::from_millis(self.hangup_grace_ms),
        }
    }
}

/// Parameters to spawn a new session inside `rustermd`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnSessionRequest {
    pub binding: crate::profiles::Binding,
    pub workspace: String,
    pub options: WireSpawnOptions,
    pub fallback: bool,
    /// Marks this one request, so that its terminal is found again when the
    /// answer is lost. An older daemon drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<String>,
}

impl SpawnSessionRequest {
    pub fn from_options(workspace: String, options: SpawnOptions, fallback: bool) -> Self {
        Self {
            workspace,
            binding: Default::default(),
            options: WireSpawnOptions::from(&options),
            fallback,
            asked: None,
        }
    }
}

/// Metadata snapshot for one live or exited daemon-owned session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Missing from protocol 1, which `daemon status` can still read.
    #[serde(default)]
    pub binding: crate::profiles::Binding,
    pub id: SessionId,
    /// The stable tab id. An older daemon does not send one.
    #[serde(default)]
    pub tab_id: Option<String>,
    pub workspace: String,
    pub folder: PathBuf,
    pub branch: Option<String>,
    pub fallback: Option<PathBuf>,
    pub pid: Option<u32>,
    pub exit: Option<ExitStatus>,
    pub status: Option<ProgramStatus>,
    pub user_input_seq: u64,
}

/// Persisted tab placement synced from GUI to daemon for seamless re-attach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonTabLayout {
    /// The stable tab id. An older daemon does not keep it.
    #[serde(default)]
    pub tab_id: Option<String>,
    pub folder: Option<PathBuf>,
    pub live: Option<SessionId>,
}

/// Persisted workspace layout synced from GUI to daemon for seamless re-attach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonWorkspaceLayout {
    pub name: String,
    pub folder: Option<PathBuf>,
    pub selected: usize,
    pub tabs: Vec<DaemonTabLayout>,
}

/// Full GUI workspace/tab layout held by `rustermd` across detach/re-attach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonLayout {
    /// All profiles and settings, in the same order as the flattened live slots.
    #[serde(default)]
    pub snapshot: Option<serde_json::Value>,
    pub selected: usize,
    pub workspaces: Vec<DaemonWorkspaceLayout>,
}

/// Handshake response from `rustermd`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloInfo {
    pub protocol_version: u32,
    pub daemon_pid: u32,
    pub uptime_secs: u64,
    pub session_count: usize,
    /// True when this daemon supports atomic lock-protected `DeliverMessage`.
    /// Older daemons omit this field, defaulting to `false` (legacy `msg` fallback).
    #[serde(default)]
    pub supports_atomic_delivery: bool,
    /// True when this daemon supports the late same-connection
    /// `DeliveryReady` -> `DeliveryDecision` authorization handshake.
    /// Older daemons omit this field, defaulting to `false`.
    #[serde(default)]
    pub supports_delivery_auth: bool,
    /// True when this daemon enforces the full shared per-tab loop gate.
    /// Remains `false` until loop scheduling and full gate wiring are complete.
    #[serde(default)]
    pub supports_loop_gate: bool,
    /// True when this daemon supports atomic guard-protected human command
    /// execution (`WriteHumanCommandSteps`). Older daemons omit this field,
    /// defaulting to `false`.
    #[serde(default)]
    pub supports_human_command_steps: bool,
}

/// Target program filter carried by [`DaemonRequest::DeliverMessage`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryFor {
    #[default]
    Anyone,
    Claude,
    ClaudeKeys {
        enter: bool,
    },
}

/// Outcome of one atomic [`DaemonRequest::DeliverMessage`] call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReply {
    pub sent: bool,
    pub stashed: bool,
    /// `true` when the shared per-tab delivery lock was busy (retryable).
    pub busy: bool,
    /// Preserved draft outcome (`"none"`, `"restored"`, `"stashed"`, `"unknown"`).
    pub draft: Option<String>,
    /// Safe diagnostic when `sent == false`.
    pub reason: Option<String>,
}

/// Full daemon status snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub protocol_version: u32,
    pub daemon_pid: u32,
    pub uptime_secs: u64,
    pub sessions: Vec<SessionInfo>,
    pub layout: Option<DaemonLayout>,
}

/// Session status, metadata, and `user_input_seq` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramStatusReply {
    pub exit: Option<ExitStatus>,
    pub status: Option<ProgramStatus>,
    pub user_input_seq: u64,
    pub folder: PathBuf,
    pub branch: Option<String>,
    pub pid: Option<u32>,
}

/// Client-to-daemon JSON-line RPC request.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum DaemonRequest {
    Pipeline {
        #[serde(default)]
        caller: Option<SessionId>,
        #[serde(default)]
        binding: Option<crate::profiles::Binding>,
        request: Box<crate::hive::Request>,
    },
    Hello {
        client_protocol: u32,
    },
    Status,
    /// Which terminal the request with this mark started. An older daemon
    /// does not know the question.
    StartedBy {
        asked: String,
    },
    SaveLayout {
        layout: DaemonLayout,
    },
    SpawnSession {
        request: SpawnSessionRequest,
    },
    WriteUser {
        id: SessionId,
        bytes_b64: String,
    },
    /// Atomic programmatic write of pre-checked steps (e.g. `Change::Checked`)
    /// holding the shared per-tab `loop_delivery_held` lock across all steps.
    /// Fails immediately when the lock is busy; never buffers as human
    /// `WriteUser`, never bumps `user_input_seq`, and never retries on disconnect.
    WriteCheckedSteps {
        id: SessionId,
        steps: Vec<(u64, String)>,
    },
    /// Atomic human-originated command execution (`Live::run_shown`) holding
    /// the shared per-tab `loop_delivery_held` lock across all validated steps
    /// and inter-step delays. Fails immediately when busy (never buffered or
    /// replayed); when accepted, writes each step via `write_user` so
    /// `user_input_seq`, `half_written`, and human-Enter barriers apply.
    WriteHumanCommandSteps {
        id: SessionId,
        steps: Vec<(u64, String)>,
    },
    /// Atomic programmatic message delivery holding the shared per-tab
    /// `loop_delivery_held` lock across draft check, paste, echo verification,
    /// Enter, and buffered human-key replay. Never buffers as human `WriteUser`
    /// and never bumps `user_input_seq` or `half_written`.
    DeliverMessage {
        id: SessionId,
        text: String,
        #[serde(default)]
        paste: bool,
        #[serde(default)]
        whom: DeliveryFor,
        /// Original program identity already met by window preflight (`deliver::Met`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        met: Option<String>,
        /// When `true`, daemon emits [`DaemonResponse::DeliveryReady`] on the
        /// dedicated connection and waits once for [`DaemonRequest::DeliveryDecision`]
        /// before the first irreversible write.
        #[serde(default)]
        require_auth: bool,
        /// Elapsed milliseconds since the original message arrived in the window
        /// (relative duration only; never serializes a local `Instant`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        came_age_ms: Option<u64>,
        /// `user_input_seq` observed by the window during its preflight `look()`.
        /// Rejected before writing if any human key arrived before lock acquire.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_user_input_seq: Option<u64>,
    },
    /// Single-use proceed/cancel decision sent by the client on the same
    /// dedicated connection immediately after [`DaemonResponse::DeliveryReady`].
    DeliveryDecision {
        proceed: bool,
    },
    SendControlInput {
        id: SessionId,
        text: String,
        submit: bool,
    },
    Resize {
        id: SessionId,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
    },
    Scroll {
        id: SessionId,
        delta_lines: i32,
    },
    ScrollToBottom {
        id: SessionId,
    },
    Snapshot {
        id: SessionId,
        /// The forms of the answer that the asker reads besides today's (#335).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        forms: Vec<String>,
    },
    TailLines {
        id: SessionId,
        max_lines: usize,
    },
    TextBetween {
        id: SessionId,
        start: Position,
        end: Position,
    },
    ProgramStatus {
        id: SessionId,
    },
    Search {
        id: SessionId,
        query: String,
    },
    ScrollToMatch {
        id: SessionId,
        query: String,
        found: SearchMatch,
    },
    ClearScrollback {
        id: SessionId,
    },
    PromptState {
        id: SessionId,
    },
    TypeAtPrompt {
        id: SessionId,
        line: String,
    },
    AcknowledgeStatus {
        id: SessionId,
    },
    CloseSession {
        id: SessionId,
    },
    TelemetrySnapshot,
    TelemetrySetOpen {
        open: bool,
    },
    TelemetrySetGate {
        limit: usize,
    },
    TelemetrySetDebug {
        session_id: String,
        enabled: bool,
    },
    TelemetryReset,
    SetAutoNudge {
        global: Option<bool>,
        sessions: Vec<(SessionId, bool)>,
        /// A window of an earlier version sends none: the rules decide.
        #[serde(default)]
        judge: crate::judge::JudgeSettings,
        /// The tabs with a panel of a question; see [`DaemonState::set_asking`].
        #[serde(default)]
        asking: Vec<SessionId>,
    },
    LoopList {
        #[serde(default)]
        tab_id: Option<String>,
    },
    Subscribe,
    Shutdown,
}

/// Daemon-to-client JSON-line RPC response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum DaemonResponse {
    Pipeline {
        value: serde_json::Value,
    },
    Ok,
    Error {
        message: String,
    },
    /// Sent by daemon on the dedicated `DeliverMessage` connection after
    /// acquiring the per-tab lock and verifying `met`/target safety, right
    /// before the first irreversible write.
    DeliveryReady,
    Delivery(DeliveryReply),
    Hello(HelloInfo),
    Status(DaemonStatus),
    StartedBy {
        id: Option<SessionId>,
    },
    SessionSpawned {
        session: SessionInfo,
    },
    Resize {
        changed: bool,
    },
    Snapshot {
        snapshot: Snapshot,
    },
    /// A screen in the shorter form. Read, it is a [`Self::Snapshot`].
    Runs(RunsScreen),
    TailLines {
        lines: Vec<String>,
    },
    Text {
        text: String,
    },
    ProgramStatus(ProgramStatusReply),
    Prompt {
        prompt: Prompt,
    },
    Matches {
        matches: Vec<SearchMatch>,
    },
    Found {
        found: Option<SearchMatch>,
    },
    Telemetry {
        snapshot: Option<TelemetrySnapshot>,
    },
    LoopList {
        records: Vec<crate::loops::LoopRecord>,
    },
    /// Returned when `WriteHumanCommandSteps` fails after at least one step
    /// already wrote, distinguishing partial/uncertain sends from clean
    /// zero-step refusals (`DaemonResponse::Error`).
    HumanCommandPartialError {
        message: String,
    },
    ShutdownAck,
}

/// [`DaemonResponse::Runs`] as it is sent, without the enum around it.
#[derive(Deserialize)]
struct RunsAnswer<'a> {
    kind: &'a str,
    snapshot: Snapshot,
    cells: runs_form::Runs,
    #[serde(default)]
    above: runs_form::Runs,
    #[serde(default)]
    below: runs_form::Runs,
}

/// [`DaemonResponse::Snapshot`] as it is sent, without the enum around it.
#[derive(Deserialize)]
struct ScreenAnswer<'a> {
    kind: &'a str,
    snapshot: Snapshot,
}

impl DaemonRequest {
    /// The question of this program for the screen of a tab.
    pub(crate) fn screen_of(id: SessionId) -> Self {
        Self::Snapshot {
            id,
            forms: vec![runs_form::RUNS.to_owned()],
        }
    }

    /// Whether it must not reach another `rustermd`, which uses the same numbers
    /// for other tabs: it changes a tab that it names by its number, starts one
    /// that gets a number, or takes text of one for a user or an agent. The
    /// reads of screen and state that keep a window current are not among
    /// these: they would ask who answers on each new connection.
    pub(crate) fn of_a_tab(&self) -> bool {
        matches!(
            self,
            Self::SpawnSession { .. }
                | Self::WriteUser { .. }
                | Self::WriteCheckedSteps { .. }
                | Self::WriteHumanCommandSteps { .. }
                | Self::DeliverMessage { .. }
                | Self::SendControlInput { .. }
                | Self::Resize { .. }
                | Self::Scroll { .. }
                | Self::ScrollToBottom { .. }
                | Self::TailLines { .. }
                | Self::TextBetween { .. }
                | Self::Search { .. }
                | Self::ScrollToMatch { .. }
                | Self::ClearScrollback { .. }
                | Self::PromptState { .. }
                | Self::TypeAtPrompt { .. }
                | Self::AcknowledgeStatus { .. }
                | Self::CloseSession { .. }
        )
    }

    /// Reads the line that answers this request.
    ///
    /// Serde reads an enum with a tag into a buffer first, which is an
    /// allocation or more for each cell of a screen. So a screen is read
    /// straight into its type (#314). Every other line, a broken one too, is
    /// read as the enum, which alone says what it means. A screen counts only
    /// when its size is right, in whichever way it was read.
    pub(crate) fn read_answer(&self, line: &str) -> serde_json::Result<DaemonResponse> {
        if matches!(self, Self::Snapshot { .. }) {
            // The start of the line says the form, so that the other one is
            // not tried first: a `rustermd` of before #335 sends today's.
            if line.trim_start().starts_with(r#"{"kind":"runs""#) {
                if let Ok(RunsAnswer {
                    kind: "runs",
                    snapshot,
                    cells,
                    above,
                    below,
                }) = serde_json::from_str(line)
                {
                    let screen = RunsScreen::from_parts(snapshot, cells, above, below);
                    return DaemonResponse::Runs(screen).checked();
                }
            } else if let Ok(ScreenAnswer {
                kind: "snapshot",
                snapshot,
            }) = serde_json::from_str(line)
            {
                return DaemonResponse::Snapshot { snapshot }.checked();
            }
        }
        serde_json::from_str::<DaemonResponse>(line)?.checked()
    }
}

impl DaemonResponse {
    /// See [`Snapshot::checked`]. Every other answer stays as it is.
    pub(crate) fn checked(self) -> serde_json::Result<Self> {
        match self {
            Self::Snapshot { snapshot } => snapshot
                .checked()
                .map(|snapshot| Self::Snapshot { snapshot })
                .map_err(serde::de::Error::custom),
            Self::Runs(screen) => screen
                .into_snapshot()
                .map(|snapshot| Self::Snapshot { snapshot })
                .map_err(serde::de::Error::custom),
            other => Ok(other),
        }
    }
}

/// Asynchronous server-push notifications delivered on a `Subscribe` stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonPush {
    Wake {
        session_id: SessionId,
    },
    Telemetry {
        snapshot: Box<TelemetrySnapshot>,
    },
    AutoNudgeFired {
        session_id: SessionId,
        reason: String,
        debounce_ms: u64,
    },
    Shutdown,
}

/// In-process lifecycle & status events delivered to registered [`DaemonState`]
/// extension hooks (used by Control Plane `#34` and auto-nudge `#36`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonEvent {
    SessionOpened {
        id: SessionId,
        workspace: String,
    },
    Output {
        id: SessionId,
    },
    StatusChanged {
        id: SessionId,
        exit: Option<ExitStatus>,
        status: Option<ProgramStatus>,
    },
    FolderChanged {
        id: SessionId,
        folder: PathBuf,
        branch: Option<String>,
    },
    SessionClosed {
        id: SessionId,
    },
    AutoNudgeConfigChanged {
        global: Option<bool>,
        sessions: Vec<(SessionId, bool)>,
    },
    AutoNudgeFired {
        id: SessionId,
        reason: String,
        debounce_ms: u64,
    },
    /// The tabs that have a panel of a question in the window (#468).
    AskingChanged {
        sessions: Vec<SessionId>,
    },
    JudgeChanged {
        settings: crate::judge::JudgeSettings,
    },
    ShuttingDown,
}

/// Private producer hook resolving the live active conversation ID for a
/// foreground `(PGID, generation)`. Never exposed over RPC.
pub(crate) type LoopConversationProducer =
    Arc<dyn Fn(Option<crate::loops::JobIdentity>) -> Option<String> + Send + Sync>;

/// Safety bound for human keystrokes buffered while a per-tab delivery lock is held.
const MAX_BUFFERED_HUMAN_KEYS: usize = 64 * 1024;

/// Exclusive per-tab RAII delivery lock shared across loops and daemon deliveries.
/// Automatically replays buffered human keys before releasing the lock on drop.
pub(crate) struct LoopDeliveryGuard {
    session: Arc<ManagedSession>,
}

impl Drop for LoopDeliveryGuard {
    fn drop(&mut self) {
        let _ = self.session.release_delivery_lock_and_replay();
    }
}

/// Production [`crate::loops::LoopTabPort`] wrapper around a real
/// [`ManagedSession`]. Never calls `deliver.rs` `Ctrl+S`/Backspace paths.
pub(crate) struct ManagedLoopTabPort {
    session: Arc<ManagedSession>,
    owns_lock: Mutex<bool>,
    stop_flag: Option<Arc<AtomicBool>>,
    /// Per-attempt question-clear authorization captured right before paste
    /// and reused unchanged through Enter submission (never re-minted after
    /// paste, preventing `OpenHere -> None` ABA across the two phases).
    delivery_auth_guard: Mutex<Option<crate::terminal::AuthEpochGuard>>,
}

impl ManagedLoopTabPort {
    fn is_stopped(&self) -> bool {
        self.stop_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
    fn live_conversation_id(&self, live_job: Option<crate::loops::JobIdentity>) -> Option<String> {
        let producer = self
            .session
            .conversation_producer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match producer {
            // Live producer is authoritative: if it returns None, NEVER fall back
            // to any previously stored conversation_id.
            Some(f) => f(live_job),
            None => self
                .session
                .conversation_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        }
    }

    fn release_owned_lock(&self) -> Vec<u8> {
        let held = self
            .session
            .loop_delivery_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut owns = self
            .owns_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !*owns {
            return Vec::new();
        }
        *owns = false;
        *self
            .delivery_auth_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        *self
            .session
            .loop_delivery_active
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = false;
        drop(owns);
        self.session.replay_and_unlock_held(held)
    }

    fn check_deliverable_status(
        snap: &crate::terminal::LoopStatusSnapshot,
    ) -> Result<(), &'static str> {
        snap.check_deliverable()
    }

    fn verify_target_matches(
        &self,
        expected_binding: &crate::loops::LoopBinding,
        expected_job: crate::loops::JobIdentity,
    ) -> Result<crate::terminal::LoopStatusSnapshot, &'static str> {
        let channel = crate::instance_name();
        if channel != expected_binding.channel
            || self.session.binding.profile_id != expected_binding.profile
            || self.session.tab_id != expected_binding.tab_id
        {
            return Err("session binding changed");
        }
        let Ok(exp_pgid) = i32::try_from(expected_job.job_id) else {
            return Err("foreground job id out of range");
        };
        let Some(snap) = self
            .session
            .transport
            .terminal()
            .loop_status_snapshot(Some((exp_pgid, expected_job.generation)))
        else {
            return Err("foreground job identity changed or unverifiable");
        };
        if snap.job_id != Some(expected_job.job_id)
            || snap.job_generation != Some(expected_job.generation)
        {
            return Err("foreground job identity mismatch");
        }
        if !self
            .session
            .transport
            .terminal()
            .verify_live_foreground_job((exp_pgid, expected_job.generation))
        {
            return Err("kernel foreground job changed or unverifiable");
        }
        if self.live_conversation_id(Some(expected_job)).as_deref()
            != Some(expected_binding.conversation_id.as_str())
        {
            return Err("live conversation id changed or unverifiable");
        }
        Ok(snap)
    }

    fn paste_only_checked(
        &self,
        text: &str,
        expected: Option<(&crate::loops::LoopBinding, crate::loops::JobIdentity)>,
    ) -> Result<(), crate::loops::LoopError> {
        use crate::input_box::Content;
        use crate::loops::{JobIdentity, QuestionState};

        if self.is_stopped() {
            return Err(crate::loops::LoopError::StoreFailed(
                "loop scheduler is stopping".into(),
            ));
        }
        let (expected_kernel_job, auth_guard) = {
            let mut held = self
                .session
                .loop_delivery_held
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if *held || !self.session.can_acquire_delivery_lock() {
                return Err(crate::loops::LoopError::DuplicateAttempt);
            }
            // Re-check all safety gates while holding the delivery lock so a
            // question, draft, or identity change arriving between observe()
            // and paste_only() can never be overwritten or ignored.
            let (question, auth_guard) = self.session.question_state_and_auth();
            if question != QuestionState::None || auth_guard.is_none() {
                return Err(crate::loops::LoopError::StoreFailed(
                    "source question state is not clear".into(),
                ));
            }
            if self.session.transport.user_half_written() {
                return Err(crate::loops::LoopError::StoreFailed(
                    "user has half-written input".into(),
                ));
            }
            if self.session.transport.terminal().is_human_turn_blocking() {
                return Err(crate::loops::LoopError::StoreFailed(
                    "waiting for human command turn to complete".into(),
                ));
            }
            let box_ok = matches!(
                read_loop_input_box(&self.session).as_ref(),
                Some(b)
                    if !b.menu
                        && !b.shell
                        && !b.cut
                        && !b.stashed
                        && matches!(b.content, Content::Empty)
            );
            if !box_ok {
                return Err(crate::loops::LoopError::StoreFailed(
                    "input box is not empty or unrecognized".into(),
                ));
            }
            let kernel_job = if let Some((expected_binding, expected_job)) = expected {
                let snap = self
                    .verify_target_matches(expected_binding, expected_job)
                    .map_err(|reason| crate::loops::LoopError::StoreFailed(reason.into()))?;
                Self::check_deliverable_status(&snap)
                    .map_err(|reason| crate::loops::LoopError::StoreFailed(reason.into()))?;
                let pgid = i32::try_from(expected_job.job_id).map_err(|_| {
                    crate::loops::LoopError::StoreFailed("foreground job id out of range".into())
                })?;
                (pgid, expected_job.generation)
            } else {
                let Some(snap) = self.session.transport.terminal().loop_status_snapshot(None)
                else {
                    return Err(crate::loops::LoopError::StoreFailed(
                        "no verifiable foreground job".into(),
                    ));
                };
                let Some(live_job) = snap
                    .job_id
                    .zip(snap.job_generation)
                    .map(|(job_id, generation)| JobIdentity { job_id, generation })
                else {
                    return Err(crate::loops::LoopError::StoreFailed(
                        "no verifiable foreground job".into(),
                    ));
                };
                let pgid = i32::try_from(live_job.job_id).map_err(|_| {
                    crate::loops::LoopError::StoreFailed("foreground job id out of range".into())
                })?;
                if !self
                    .session
                    .transport
                    .terminal()
                    .verify_live_foreground_job((pgid, live_job.generation))
                {
                    return Err(crate::loops::LoopError::StoreFailed(
                        "kernel foreground job changed or unverifiable".into(),
                    ));
                }
                Self::check_deliverable_status(&snap)
                    .map_err(|reason| crate::loops::LoopError::StoreFailed(reason.into()))?;
                if self.live_conversation_id(Some(live_job)).is_none() {
                    return Err(crate::loops::LoopError::StoreFailed(
                        "no trusted live conversation id".into(),
                    ));
                }
                (pgid, live_job.generation)
            };
            *held = true;
            *self
                .owns_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = true;
            *self
                .delivery_auth_guard
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = auth_guard.clone();
            (kernel_job, auth_guard)
        };
        if self.is_stopped() {
            let _ = self.release_owned_lock();
            return Err(crate::loops::LoopError::StoreFailed(
                "loop scheduler is stopping".into(),
            ));
        }
        match self.session.transport.loop_paste_guarded_with_auth(
            text,
            expected_kernel_job,
            LOOP_GUARDED_WRITE_TIMEOUT,
            self.stop_flag.clone(),
            auth_guard,
        ) {
            Ok(crate::terminal::GuardWriteOutcome::Complete) => {}
            Ok(crate::terminal::GuardWriteOutcome::RejectedZero) => {
                let _ = self.release_owned_lock();
                return Err(crate::loops::LoopError::StoreFailed(
                    "kernel foreground job changed before paste write".into(),
                ));
            }
            Ok(crate::terminal::GuardWriteOutcome::PartialUnknown) => {
                let _ = self.release_owned_lock();
                return Err(crate::loops::LoopError::StoreFailed(
                    "guarded paste interrupted after partial write".into(),
                ));
            }
            Err(err) => {
                let _ = self.release_owned_lock();
                return Err(crate::loops::LoopError::StoreFailed(err.to_string()));
            }
        }
        *self
            .session
            .loop_delivery_active
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        Ok(())
    }

    fn confirm_and_submit_enter_checked(
        &self,
        expected: Option<(&crate::loops::LoopBinding, crate::loops::JobIdentity, &str)>,
    ) -> (crate::loops::EnterConfirm, u64) {
        use crate::input_box::Content;
        use crate::terminal::State;

        {
            let held = self
                .session
                .loop_delivery_held
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let owns = *self
                .owns_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !owns || !*held {
                return (crate::loops::EnterConfirm::NotSent, 0);
            }
            let mut active = self
                .session
                .loop_delivery_active
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !*active {
                return (crate::loops::EnterConfirm::NotSent, 0);
            }
            *active = false;
        }

        let before = self.session.transport.terminal().loop_status_snapshot(None);
        let before_job = before.as_ref().and_then(|s| s.job_id.zip(s.job_generation));
        let mut before_seq = match (expected, before_job) {
            (Some((_, exp_job, _)), Some(job)) if job == (exp_job.job_id, exp_job.generation) => {
                before.as_ref().map_or(0, |s| s.report_seq)
            }
            (None, Some(_)) => before.as_ref().map_or(0, |s| s.report_seq),
            _ => 0,
        };
        let original_auth_guard = self
            .delivery_auth_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(auth_guard) = original_auth_guard else {
            return (crate::loops::EnterConfirm::NotSent, before_seq);
        };
        if !auth_guard.is_valid() {
            return (crate::loops::EnterConfirm::NotSent, before_seq);
        }
        let expected_job = if let Some((expected_binding, exp_job, expected_text)) = expected {
            // Re-verify ALL gates immediately before writing `\r`. If anything
            // changed during the pre-Enter intent save, send 0 Enter.
            if self.session.transport.user_half_written() {
                return (crate::loops::EnterConfirm::NotSent, before_seq);
            }
            let box_matches = matches!(
                read_loop_input_box(&self.session).as_ref(),
                Some(b)
                    if !b.menu
                        && !b.shell
                        && !b.cut
                        && !b.stashed
                        && matches!(&b.content, Content::Draft(t) if t == expected_text)
            );
            if !box_matches {
                return (crate::loops::EnterConfirm::NotSent, before_seq);
            }
            let Ok(snap) = self.verify_target_matches(expected_binding, exp_job) else {
                return (crate::loops::EnterConfirm::NotSent, before_seq);
            };
            // Retain the verified same-job snapshot's report_seq even if
            // check_deliverable_status rejects below.
            before_seq = before_seq.max(snap.report_seq);
            if Self::check_deliverable_status(&snap).is_err() {
                return (crate::loops::EnterConfirm::NotSent, before_seq);
            }
            exp_job
        } else {
            let Some((job_id, generation)) =
                before.as_ref().and_then(|s| s.job_id.zip(s.job_generation))
            else {
                // Without a verifiable foreground job identity before Enter,
                // never send `\r`; fail closed as NotSent.
                return (crate::loops::EnterConfirm::NotSent, before_seq);
            };
            crate::loops::JobIdentity { job_id, generation }
        };

        let Ok(exp_pgid) = i32::try_from(expected_job.job_id) else {
            return (crate::loops::EnterConfirm::Unknown, before_seq);
        };
        let expected_kernel_job = (exp_pgid, expected_job.generation);
        if !self
            .session
            .transport
            .terminal()
            .verify_live_foreground_job(expected_kernel_job)
        {
            return (crate::loops::EnterConfirm::Unknown, before_seq);
        }

        if self.is_stopped() || !auth_guard.is_valid() {
            return (crate::loops::EnterConfirm::Unknown, before_seq);
        }
        match self.session.transport.loop_submit_enter_guarded_with_auth(
            expected_kernel_job,
            LOOP_GUARDED_WRITE_TIMEOUT,
            self.stop_flag.clone(),
            Some(auth_guard),
        ) {
            Ok(crate::terminal::GuardWriteOutcome::Complete) => {}
            Ok(crate::terminal::GuardWriteOutcome::RejectedZero)
            | Ok(crate::terminal::GuardWriteOutcome::PartialUnknown)
            | Err(_) => {
                return (crate::loops::EnterConfirm::Unknown, before_seq);
            }
        }
        #[cfg(test)]
        {
            let hook = self
                .session
                .after_enter_submit_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }

        // PTY write Ok(()) only means bytes were queued. Require ALL of:
        // 1. Same foreground (job_id, job_generation).
        // 2. Fresh root Working report (report_seq > before_seq, !from_ack).
        // 3. Recognized input box cleared to Empty (no menu/shell/cut/stashed).
        // Otherwise return Unknown without retrying Enter.
        let deadline = Instant::now() + ENTER_CONFIRM_TIMEOUT;
        let mut latest_trusted_seq = before_seq;
        loop {
            if let Some(snap) = self.session.transport.terminal().loop_status_snapshot(None) {
                #[cfg(test)]
                {
                    let hook = self
                        .session
                        .on_confirm_poll_snapshot_hook
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(hook) = hook {
                        hook(&snap);
                    }
                }
                let current_job = snap.job_id.zip(snap.job_generation);
                if snap.job_id == Some(expected_job.job_id) && snap.job_generation.is_none() {
                    // Fresh OSC 7501 reports clear `leader_born` until the next
                    // `records.jobs()` pass (`status.rs:637`). Wait only within
                    // the original `deadline` for the real birth to backfill;
                    // never guess or reuse the old generation.
                } else if current_job != Some((expected_job.job_id, expected_job.generation)) {
                    return (crate::loops::EnterConfirm::Unknown, latest_trusted_seq);
                } else {
                    latest_trusted_seq = latest_trusted_seq.max(snap.report_seq);
                    let fresh_root_working = snap.report_seq > before_seq
                        && !snap.from_ack
                        && snap.state == Some(State::Working);
                    if fresh_root_working {
                        let box_cleared = matches!(
                            read_loop_input_box(&self.session).as_ref(),
                            Some(b)
                                if !b.menu
                                    && !b.shell
                                    && !b.cut
                                    && !b.stashed
                                    && matches!(b.content, Content::Empty)
                        );
                        if box_cleared {
                            if !self
                                .session
                                .transport
                                .terminal()
                                .verify_live_foreground_job(expected_kernel_job)
                            {
                                return (crate::loops::EnterConfirm::Unknown, latest_trusted_seq);
                            }
                            if let Some((expected_binding, _, _)) = expected {
                                if self.live_conversation_id(Some(expected_job)).as_deref()
                                    != Some(expected_binding.conversation_id.as_str())
                                {
                                    return (
                                        crate::loops::EnterConfirm::Unknown,
                                        latest_trusted_seq,
                                    );
                                }
                            }
                            return (crate::loops::EnterConfirm::Confirmed, snap.report_seq);
                        }
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return (crate::loops::EnterConfirm::Unknown, latest_trusted_seq);
            }
            thread::sleep((deadline - now).min(ENTER_CONFIRM_POLL));
        }
    }
}

impl Drop for ManagedLoopTabPort {
    fn drop(&mut self) {
        let _ = self.release_owned_lock();
    }
}

struct LoopInputBox {
    content: crate::input_box::Content,
    stashed: bool,
    shell: bool,
    cut: bool,
    menu: bool,
}

fn is_loop_watch_satisfied(session: &ManagedSession, kind: crate::loops::WaitWatch) -> bool {
    use crate::loops::WaitWatch;

    match kind {
        WaitWatch::None => false,
        WaitWatch::InputClear => is_loop_input_box_clear(session),
        WaitWatch::BracketedPasteEnabled => session.transport.terminal().bracketed_paste_enabled(),
        WaitWatch::RawDeliverableAfter {
            expected_job,
            after_seq,
        } => {
            let Ok(exp_pgid) = i32::try_from(expected_job.job_id) else {
                return false;
            };
            let Some(snap) = session
                .transport
                .terminal()
                .loop_status_snapshot(Some((exp_pgid, expected_job.generation)))
            else {
                return false;
            };
            snap.job_id == Some(expected_job.job_id)
                && snap.job_generation == Some(expected_job.generation)
                && snap.report_seq > after_seq
                && snap.check_deliverable().is_ok()
        }
    }
}

fn is_loop_input_box_clear(session: &ManagedSession) -> bool {
    if session.transport.user_half_written() {
        return false;
    }
    matches!(
        read_loop_input_box(session).as_ref(),
        Some(b)
            if !b.menu
                && !b.shell
                && !b.cut
                && !b.stashed
                && matches!(b.content, crate::input_box::Content::Empty)
    )
}

fn read_loop_input_box(session: &ManagedSession) -> Option<LoopInputBox> {
    let screen = session.transport.snapshot();
    let (_, status) = session.transport.program_status();
    let app = status.and_then(|s| s.app);
    match app.as_deref() {
        Some("claude-code") => crate::input_box::read(&screen).map(|b| LoopInputBox {
            content: b.content,
            stashed: b.stashed,
            shell: b.shell,
            cut: b.cut,
            menu: b.menu,
        }),
        Some("antigravity") => crate::input_box::read_agy(&screen).map(|b| LoopInputBox {
            shell: matches!(b.content, crate::input_box::Content::Shell),
            content: b.content,
            stashed: false,
            cut: false,
            menu: false,
        }),
        Some("codex") => crate::input_box::read_codex(&screen).map(|b| LoopInputBox {
            content: b.content,
            stashed: false,
            shell: b.shell,
            cut: b.cut,
            menu: b.menu,
        }),
        _ => None,
    }
}

/// Bounded wait for a guarded loop write (`master.write`) to complete.
const LOOP_GUARDED_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded wait for a short delayed verbatim paste echo inside `pre_enter_observe`.
const PRE_ENTER_ECHO_TIMEOUT: Duration = Duration::from_millis(150);
const PRE_ENTER_ECHO_POLL: Duration = Duration::from_millis(10);

/// Bounded wait for a verifiable submit receipt after sending `\r`.
const ENTER_CONFIRM_TIMEOUT: Duration = Duration::from_millis(250);
const ENTER_CONFIRM_POLL: Duration = Duration::from_millis(10);

impl crate::loops::LoopTabPort for ManagedLoopTabPort {
    fn observe(&self) -> crate::loops::TabObservation {
        use crate::input_box::Content;
        use crate::loops::{AgentStatus, BoxState, JobIdentity, TabObservation};
        use crate::terminal::State;

        let snap = self.session.transport.terminal().loop_status_snapshot(None);
        let kernel_fg = self.session.transport.terminal().live_foreground_job();
        let question = *self
            .session
            .question_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let half_written = self.session.transport.user_half_written();
        let bracketed_paste = self.session.transport.terminal().bracketed_paste_enabled();
        let (status, status_from_ack, any_working_or_blocked, report_seq, live_job) = match snap {
            Some(s) => {
                let st = s.state.map(|state| match state {
                    State::Idle => AgentStatus::Idle,
                    State::Working => AgentStatus::Working,
                    State::Done => AgentStatus::Done,
                    State::Error => AgentStatus::Error,
                    State::Blocked => AgentStatus::Blocked,
                });
                let live = s.job_id.zip(s.job_generation).and_then(|(job_id, born)| {
                    let pgid = i32::try_from(job_id).ok()?;
                    (kernel_fg == Some((pgid, born))).then_some(JobIdentity {
                        job_id,
                        generation: born,
                    })
                });
                (st, s.from_ack, s.any_working_or_blocked, s.report_seq, live)
            }
            None => (None, false, false, 0, None),
        };
        let box_state = match read_loop_input_box(&self.session) {
            None => BoxState::Unknown,
            Some(b) if b.menu => BoxState::Menu,
            Some(b) if b.shell || matches!(b.content, Content::Shell) => BoxState::ShellMode,
            Some(b) if b.stashed => BoxState::Unknown,
            Some(b) => match b.content {
                // Never trim whitespace-only drafts to guess an empty box.
                Content::Draft(text) => BoxState::Draft(text),
                Content::Shell => BoxState::ShellMode,
                Content::Empty if half_written => BoxState::HalfLine,
                Content::Empty => BoxState::Empty,
            },
        };

        let conversation_id = self.live_conversation_id(live_job);

        TabObservation {
            channel: crate::instance_name().to_owned(),
            profile: self.session.binding.profile_id.clone(),
            tab_id: self.session.tab_id.clone(),
            numeric_session_id: self.session.id,
            conversation_id,
            live_job,
            tab_started: self.session.transport.terminal().exit_status().is_none(),
            trusted_foreground_agent: live_job.is_some(),
            status,
            any_working_or_blocked,
            status_from_ack,
            bracketed_paste,
            box_state,
            question,
            previous_turn_completed: !self.session.transport.terminal().is_human_turn_blocking(),
            report_seq,
            last_human_key_age_ms: None,
            daemon_supports_gate: true,
        }
    }

    fn pre_enter_observe(&self, expected_text: &str) -> crate::loops::PreEnterObservation {
        use crate::input_box::Content;
        use crate::loops::{JobIdentity, QuestionState};

        let deadline = Instant::now() + PRE_ENTER_ECHO_TIMEOUT;
        let mut initial_identity: Option<(Option<JobIdentity>, Option<String>)> = None;
        loop {
            let snap = self.session.transport.terminal().loop_status_snapshot(None);
            let kernel_fg = self.session.transport.terminal().live_foreground_job();
            let live_job =
                snap.and_then(|s| s.job_id.zip(s.job_generation))
                    .and_then(|(job_id, born)| {
                        let pgid = i32::try_from(job_id).ok()?;
                        (kernel_fg == Some((pgid, born))).then_some(JobIdentity {
                            job_id,
                            generation: born,
                        })
                    });
            let question = *self
                .session
                .question_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let half_written = self.session.transport.user_half_written();
            let conversation_id = self.live_conversation_id(live_job);
            let box_now = read_loop_input_box(&self.session);
            let pasted_text_matches_verbatim = matches!(
                box_now.as_ref(),
                Some(b)
                    if !b.menu
                        && !b.shell
                        && !b.cut
                        && !b.stashed
                        && matches!(&b.content, Content::Draft(text) if text == expected_text)
            );
            let box_blocked = matches!(
                box_now.as_ref(),
                Some(b) if b.menu || b.shell || b.stashed || matches!(b.content, Content::Shell)
            );
            let prompt_or_menu_or_shell =
                question != QuestionState::None || half_written || box_blocked;
            let current_identity = (live_job, conversation_id.clone());
            let identity_changed = initial_identity
                .as_ref()
                .is_some_and(|prev| *prev != current_identity);
            if initial_identity.is_none() {
                initial_identity = Some(current_identity);
            }

            // Wait briefly ONLY while the recognized input box is still empty
            // (not yet painted after a real paste) and no gate condition failed.
            // Immediately fail closed on unknown, mismatch, cut, stashed, menu,
            // shell, question, half-written input, or identity change.
            let waiting_for_echo = !pasted_text_matches_verbatim
                && !prompt_or_menu_or_shell
                && !identity_changed
                && matches!(
                    box_now.as_ref(),
                    Some(b)
                        if !b.menu
                            && !b.shell
                            && !b.cut
                            && !b.stashed
                            && matches!(b.content, Content::Empty)
                );
            let now = Instant::now();
            if !waiting_for_echo || now >= deadline {
                return crate::loops::PreEnterObservation {
                    channel: crate::instance_name().to_owned(),
                    profile: self.session.binding.profile_id.clone(),
                    tab_id: self.session.tab_id.clone(),
                    conversation_id,
                    live_job,
                    pasted_text_matches_verbatim,
                    new_prompt_or_menu_or_shell: prompt_or_menu_or_shell,
                };
            }
            thread::sleep((deadline - now).min(PRE_ENTER_ECHO_POLL));
        }
    }

    fn paste_only(&self, text: &str) -> Result<(), crate::loops::LoopError> {
        self.paste_only_checked(text, None)
    }

    fn paste_only_for_target(
        &self,
        text: &str,
        expected_binding: &crate::loops::LoopBinding,
        expected_job: crate::loops::JobIdentity,
    ) -> Result<(), crate::loops::LoopError> {
        self.paste_only_checked(text, Some((expected_binding, expected_job)))
    }

    fn confirm_and_submit_enter(&self) -> (crate::loops::EnterConfirm, u64) {
        self.confirm_and_submit_enter_checked(None)
    }

    fn confirm_and_submit_enter_for_target(
        &self,
        expected_binding: &crate::loops::LoopBinding,
        expected_job: crate::loops::JobIdentity,
        expected_text: &str,
    ) -> (crate::loops::EnterConfirm, u64) {
        self.confirm_and_submit_enter_checked(Some((expected_binding, expected_job, expected_text)))
    }

    fn drain_buffered_human_keys(&self) -> Vec<u8> {
        self.release_owned_lock()
    }
}

pub type DaemonEventListener = Arc<dyn Fn(DaemonEvent) + Send + Sync>;

#[cfg(test)]
type ConfirmPollSnapshotHook = Box<dyn FnOnce(&crate::terminal::LoopStatusSnapshot) + Send>;

/// Server-assigned session creation origin used to verify loop callers.
/// Never populated from JSON wire fields or environment variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionOrigin {
    TrustedDirect,
    UntrustedRawWire,
}

struct ManagedSession {
    pub binding: crate::profiles::Binding,
    id: SessionId,
    tab_id: String,
    origin: SessionOrigin,
    /// Weak back-pointer used only to notify an active one-shot loop input-clear
    /// watch after buffered human keys replay and the delivery lock is released.
    daemon_state: std::sync::Weak<DaemonState>,
    child_born_us: Option<u64>,
    asked: Option<String>,
    workspace: String,
    fallback: Option<PathBuf>,
    folder: Arc<Mutex<PathBuf>>,
    branch: Arc<Mutex<Option<String>>>,
    last_resize: Mutex<Option<(u16, u16, u16, u16)>>,
    /// Source-tab question state for loop safety gates (defaults to `Unverifiable`).
    question_state: Mutex<crate::loops::QuestionState>,
    /// Monotonic per-session authorization epoch for trusted question clearance
    /// (odd = verified `QuestionState::None`; even = revoked/unverifiable).
    /// Checked lock-free immediately before every guarded `master.write()`.
    question_clear_epoch: Arc<AtomicU64>,
    /// Trusted active conversation ID for this session (`None` fails closed).
    conversation_id: Mutex<Option<String>>,
    /// Private producer hook for live conversation resolution (never exposed over RPC).
    conversation_producer: Mutex<Option<LoopConversationProducer>>,
    /// True while this session holds an active loop paste awaiting single-use Enter.
    loop_delivery_active: Mutex<bool>,
    /// Exclusive per-tab delivery lock flag backed by RAII [`LoopDeliveryGuard`].
    loop_delivery_held: Mutex<bool>,
    /// Monotonic count of successful non-empty programmatic delivery writes
    /// (`DeliverMessage` and `WriteCheckedSteps`) exposed on wire
    /// `user_input_seq` without polluting pure-human `transport.user_input_seq()`.
    delivered_input_seq: AtomicU64,
    /// Human keystroke batches buffered in arrival order while `loop_delivery_held` is true.
    /// Each accepted `WriteUser` chunk stays a separate batch so `half_written`
    /// boundaries (e.g. `Ctrl+C`, `\r`) are preserved identically on replay.
    buffered_human_keys: Mutex<VecDeque<Vec<u8>>>,
    #[cfg(test)]
    before_unheld_write_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_enter_submit_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    on_confirm_poll_snapshot_hook: Mutex<Option<ConfirmPollSnapshotHook>>,
    #[cfg(test)]
    on_delivery_look_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    on_after_delivery_paste_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    transport: Arc<InProcessTransport>,
    /// Keeps per-session rate limiters alive until the session is closed.
    _output_limiter: Arc<wake::Limiter>,
    _status_limiter: Arc<wake::Limiter>,
    _folder_limiter: Arc<wake::Limiter>,
}

impl ManagedSession {
    fn info(&self) -> SessionInfo {
        let (exit, status) = self.transport.program_status();
        SessionInfo {
            binding: self.binding.clone(),
            id: self.id,
            tab_id: Some(self.tab_id.clone()),
            workspace: self.workspace.clone(),
            folder: self
                .folder
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            branch: self
                .branch
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            fallback: self.fallback.clone(),
            pid: self.transport.pid(),
            exit,
            status,
            user_input_seq: self.wire_input_seq(),
        }
    }

    /// Single authoritative updater for `question_state` and its monotonic
    /// `question_clear_epoch` (odd = verified `None`; even = revoked/unknown).
    /// Repeated verified `None -> None` updates preserve the epoch so benign
    /// duplicate snapshots never interrupt an in-flight delivery.
    fn set_question_state(&self, next: crate::loops::QuestionState) {
        let mut cur = self
            .question_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let prev = *cur;
        *cur = next;
        if prev == crate::loops::QuestionState::None && next == crate::loops::QuestionState::None {
            return;
        }
        let cur_epoch = self.question_clear_epoch.load(Ordering::Acquire);
        let next_epoch = if next == crate::loops::QuestionState::None {
            cur_epoch.saturating_add(1) | 1
        } else {
            cur_epoch.saturating_add(2) & !1
        };
        self.question_clear_epoch
            .store(next_epoch, Ordering::Release);
    }

    /// Atomically reads `question_state` and captures its lock-free
    /// [`crate::terminal::AuthEpochGuard`] when verified `QuestionState::None`.
    fn question_state_and_auth(
        &self,
    ) -> (
        crate::loops::QuestionState,
        Option<crate::terminal::AuthEpochGuard>,
    ) {
        let state_guard = self
            .question_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let state = *state_guard;
        let guard = if state == crate::loops::QuestionState::None {
            let expected = self.question_clear_epoch.load(Ordering::Acquire);
            (expected & 1 == 1).then(|| crate::terminal::AuthEpochGuard {
                epoch: Arc::clone(&self.question_clear_epoch),
                expected,
            })
        } else {
            None
        };
        drop(state_guard);
        (state, guard)
    }

    /// Rejects new delivery locks while buffered human batches or `Terminal`'s
    /// bounded `deferred_replay` reserve have not yet drained into the PTY FIFO.
    fn can_acquire_delivery_lock(&self) -> bool {
        if !self
            .buffered_human_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
        {
            return false;
        }
        !self.transport.terminal().has_deferred_replay()
    }

    /// Single shared replay-and-unlock path for both `ManagedLoopTabPort` and
    /// `LoopDeliveryGuard`. Replays buffered human keys into the PTY FIFO
    /// **while `loop_delivery_held` is still held** so no subsequent
    /// `WriteUser` can overtake them, and releases the lock only after
    /// replay completes (or a bounded `WouldBlock` budget expires while
    /// retaining un-written bytes in order for the next `WriteUser`).
    fn release_delivery_lock_and_replay(&self) -> Vec<u8> {
        let held = self
            .loop_delivery_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.replay_and_unlock_held(held)
    }

    fn replay_and_unlock_held(&self, mut held: MutexGuard<'_, bool>) -> Vec<u8> {
        let mut replayed = Vec::new();
        loop {
            let next_batch = self
                .buffered_human_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            let Some(batch) = next_batch else {
                break;
            };
            match self.transport.write_buffered_user_replay(&batch) {
                Ok(()) => {
                    replayed.extend_from_slice(&batch);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    // Only reachable when the bounded 64 KiB replay reserve is
                    // also full: retain the batch in order without sleeping or
                    // spinning on UI/daemon paths.
                    self.buffered_human_keys
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push_front(batch);
                    break;
                }
                Err(err) => {
                    // Permanent write failure (e.g. BrokenPipe): never spin or log
                    // raw human key bytes; clear remaining queue and log safe summary.
                    self.buffered_human_keys
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clear();
                    eprintln!(
                        "rustermd: failed to replay buffered human keys after delivery (kind={:?})",
                        err.kind()
                    );
                    break;
                }
            }
        }
        *held = false;
        drop(held);
        if !replayed.is_empty() {
            if let Some(state) = self.daemon_state.upgrade() {
                state.maybe_notify_loop_input_clear(self.id);
            }
        }
        replayed
    }

    fn wire_input_seq(&self) -> u64 {
        self.transport
            .user_input_seq()
            .saturating_add(self.delivered_input_seq.load(Ordering::Acquire))
    }

    fn status_reply(&self) -> ProgramStatusReply {
        let (exit, status) = self.transport.program_status();
        ProgramStatusReply {
            exit,
            status,
            user_input_seq: self.wire_input_seq(),
            folder: self
                .folder
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            branch: self
                .branch
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            pid: self.transport.pid(),
        }
    }
}

#[derive(Default)]
struct SubscriberPending {
    dirty_sessions: BTreeSet<SessionId>,
    telemetry: Option<TelemetrySnapshot>,
    auto_nudges: Vec<(SessionId, String, u64)>,
    shutdown: bool,
    closed: bool,
}

struct Subscriber {
    trusted_window: bool,
    pending: Mutex<SubscriberPending>,
    cv: Condvar,
}

impl Subscriber {
    fn new(trusted_window: bool) -> Arc<Self> {
        Arc::new(Self {
            trusted_window,
            pending: Mutex::new(SubscriberPending::default()),
            cv: Condvar::new(),
        })
    }

    fn wake_session(&self, id: SessionId) {
        let mut p = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if p.closed {
            return;
        }
        p.dirty_sessions.insert(id);
        self.cv.notify_one();
    }

    fn push_telemetry(&self, snap: TelemetrySnapshot) {
        let mut p = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if p.closed {
            return;
        }
        p.telemetry = Some(snap);
        self.cv.notify_one();
    }

    fn signal_shutdown(&self) {
        let mut p = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        p.shutdown = true;
        self.cv.notify_one();
    }

    fn close(&self) {
        let mut p = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        p.closed = true;
        self.cv.notify_one();
    }
}

/// Shared, thread-safe state owned by `rustermd`.
///
/// Designed as the central extension hook so Control Plane (`#34`) and
/// auto-nudge (`#36`) attach directly onto `Arc<DaemonState>` without
/// duplicating PTY or session ownership.
pub struct DaemonState {
    hive: crate::hive::Service,
    hive_socket: std::sync::OnceLock<PathBuf>,
    sessions: Mutex<BTreeMap<SessionId, Arc<ManagedSession>>>,
    next_id: AtomicU64,
    started_at: Instant,
    layout: Mutex<Option<DaemonLayout>>,
    status_notifier: Arc<(Mutex<u64>, Condvar)>,
    listeners: Mutex<Vec<DaemonEventListener>>,
    subscribers: Mutex<Vec<Arc<Subscriber>>>,
    rush_dirs: Option<RushDirs>,
    rush: Mutex<Option<RushBridge>>,
    latest_telemetry: Mutex<Option<TelemetrySnapshot>>,
    shutting_down: AtomicBool,
    /// Who waits for a stop to begin sleeps here. See
    /// [`DaemonState::wait_until_stopping`].
    stop_began: (Mutex<()>, Condvar),
    /// How often somebody who waits for a stop to begin has looked.
    #[cfg(test)]
    stop_looks: AtomicU64,
    /// One for each accept loop on this state. It listens at the other end, and
    /// hears there that a stop has begun.
    accepting: Mutex<Vec<UnixStream>>,
    /// Held while the sessions are ended, so that every caller of
    /// [`DaemonState::shutdown`] returns only after they are gone. The value
    /// says whether `ShuttingDown` was emitted.
    stopping: Mutex<bool>,
    /// Read while a session is opened. A stop writes it once, to wait for the
    /// sessions that are not in the map yet.
    opening: RwLock<()>,
    /// The threads that wait for closed sessions to end.
    closing: Mutex<Vec<JoinHandle<()>>>,
    /// Optional single-writer daemon loop scheduler state (weakly referenced by
    /// the background thread to prevent `Arc` cycles).
    loop_scheduler: Mutex<Option<Arc<LoopSchedulerShared>>>,
}

/// Bounded wait when stopping the single-writer loop scheduler thread.
const LOOP_SCHEDULER_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded capacity for queued external loop commands handled by the scheduler worker.
const LOOP_CMD_QUEUE_CAPACITY: usize = 32;
/// Bounded wait for a single loop command reply from the scheduler worker.
const LOOP_CMD_TIMEOUT: Duration = Duration::from_secs(5);
/// Documented error returned when a loop caller cannot be independently verified.
const LOOP_UNAUTHORIZED_MSG: &str = "loop caller identity could not be verified";

type LoopReplySlot<T> = Arc<(Mutex<Option<Result<T, String>>>, Condvar)>;

enum LoopCommand {
    List {
        caller: crate::loops::CallerContext,
        tab_id: Option<String>,
        reply: LoopReplySlot<Vec<crate::loops::LoopRecord>>,
    },
}

impl LoopCommand {
    fn reject(self, message: &str) {
        match self {
            Self::List { reply, .. } => finish_loop_reply(&reply, Err(message.to_owned())),
        }
    }
}

fn finish_loop_reply<T>(slot: &LoopReplySlot<T>, value: Result<T, String>) {
    let mut guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.is_none() {
        *guard = Some(value);
        slot.1.notify_all();
    }
}

fn wait_loop_reply<T>(slot: &LoopReplySlot<T>, timeout: Duration) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    let mut guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if let Some(res) = guard.take() {
            return res;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("loop scheduler command timed out".into());
        }
        guard = slot
            .1
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

struct LoopWakeState {
    gen: u64,
    stop: bool,
    finished: bool,
    commands: VecDeque<LoopCommand>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoopTabWatch {
    gen: u64,
    kind: crate::loops::WaitWatch,
}

struct InputClearWatches {
    entries: BTreeMap<SessionId, LoopTabWatch>,
    next_gen: u64,
}

impl Default for InputClearWatches {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            next_gen: 1,
        }
    }
}

struct LoopSchedulerShared {
    wake_state: Mutex<LoopWakeState>,
    cv: Condvar,
    /// Lock-free one-way stop signal propagated to scheduler-owned guarded PTY
    /// writes so queued/partial/retry writes abort immediately on `signal_stop()`.
    stop_flag: Arc<AtomicBool>,
    /// O(1) gate so the 60 Hz output limiter skips map locking and screen
    /// parsing whenever no trusted session is waiting on input/draft clear.
    has_input_watches: AtomicBool,
    input_watches: Mutex<InputClearWatches>,
    loop_count: AtomicUsize,
    has_active_loops: AtomicBool,
    wake_count: AtomicU64,
    #[cfg(test)]
    waiting: AtomicBool,
    ready: AtomicBool,
}

impl LoopSchedulerShared {
    fn notify(&self) {
        let mut ws = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ws.gen = ws.gen.wrapping_add(1);
        self.cv.notify_all();
    }

    fn set_loop_watch(&self, id: SessionId, kind: crate::loops::WaitWatch) -> u64 {
        let mut watches = self
            .input_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let gen = watches.next_gen;
        watches.next_gen = watches.next_gen.wrapping_add(1).max(1);
        watches.entries.insert(id, LoopTabWatch { gen, kind });
        self.has_input_watches.store(true, Ordering::Release);
        gen
    }

    fn input_watch(&self, id: SessionId) -> Option<LoopTabWatch> {
        self.input_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .get(&id)
            .copied()
    }

    fn remove_input_watch(&self, id: SessionId) {
        let mut watches = self
            .input_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if watches.entries.remove(&id).is_some() {
            self.has_input_watches
                .store(!watches.entries.is_empty(), Ordering::Release);
        }
    }

    fn remove_input_watch_if_gen(&self, id: SessionId, watch_gen: u64) {
        let mut watches = self
            .input_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if watches.entries.get(&id).map(|w| w.gen) == Some(watch_gen) {
            watches.entries.remove(&id);
            self.has_input_watches
                .store(!watches.entries.is_empty(), Ordering::Release);
        }
    }

    fn retain_input_watches(&self, keep: &BTreeSet<SessionId>) {
        let mut watches = self
            .input_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        watches.entries.retain(|id, _| keep.contains(id));
        self.has_input_watches
            .store(!watches.entries.is_empty(), Ordering::Release);
    }

    fn clear_input_watches(&self) {
        let mut watches = self
            .input_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        watches.entries.clear();
        self.has_input_watches.store(false, Ordering::Release);
    }

    fn fire_input_watch_if_gen(&self, id: SessionId, watch_gen: u64) {
        let mut ws = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ws.stop || self.stop_requested() {
            return;
        }
        let mut watches = self
            .input_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if watches.entries.get(&id).map(|w| w.gen) == Some(watch_gen) {
            watches.entries.remove(&id);
            self.has_input_watches
                .store(!watches.entries.is_empty(), Ordering::Release);
            ws.gen = ws.gen.wrapping_add(1);
            self.cv.notify_all();
        }
    }

    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        let pending = {
            let mut ws = self
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            ws.stop = true;
            ws.gen = ws.gen.wrapping_add(1);
            self.clear_input_watches();
            self.cv.notify_all();
            std::mem::take(&mut ws.commands)
        };
        for cmd in pending {
            cmd.reject("loop scheduler is stopping");
        }
    }

    fn begin_cycle(&self) -> (u64, usize, bool) {
        let ws = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (ws.gen, ws.commands.len(), ws.stop)
    }

    fn take_next_command(&self) -> (Option<LoopCommand>, bool) {
        let mut ws = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ws.stop {
            return (None, true);
        }
        (ws.commands.pop_front(), false)
    }

    fn stop_requested(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
    }

    fn is_stopped(&self) -> bool {
        if self.stop_flag.load(Ordering::Acquire) {
            return true;
        }
        let ws = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ws.stop || !self.ready.load(Ordering::Acquire)
    }

    fn mark_finished(&self) {
        self.ready.store(false, Ordering::Release);
        let pending = {
            let mut ws = self
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            ws.finished = true;
            self.clear_input_watches();
            self.cv.notify_all();
            std::mem::take(&mut ws.commands)
        };
        for cmd in pending {
            cmd.reject("loop scheduler is stopping");
        }
    }

    fn enqueue_command(&self, cmd: LoopCommand) -> Result<(), String> {
        let mut ws = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ws.stop || ws.finished || !self.ready.load(Ordering::Acquire) {
            return Err("loop scheduler is not running".into());
        }
        if ws.commands.len() >= LOOP_CMD_QUEUE_CAPACITY {
            return Err("loop scheduler command queue is full".into());
        }
        ws.commands.push_back(cmd);
        ws.gen = ws.gen.wrapping_add(1);
        self.cv.notify_all();
        Ok(())
    }

    fn wait_finished_bounded(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut ws = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while !ws.finished {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            ws = self
                .cv
                .wait_timeout(ws, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

/// Owned handle to the single background loop scheduler attached to a
/// [`DaemonState`]. Only the true owner handle (`owns_worker == true`) stops
/// and bounded-joins the worker thread; duplicate handles never stop it.
pub struct LoopSchedulerHandle {
    shared: Arc<LoopSchedulerShared>,
    thread: Option<JoinHandle<()>>,
    owns_worker: bool,
}

impl LoopSchedulerHandle {
    pub fn wake(&self) {
        self.shared.notify();
    }

    #[cfg(test)]
    pub(crate) fn loop_count(&self) -> usize {
        self.shared.loop_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn wake_count(&self) -> u64 {
        self.shared.wake_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn wait_until_parked(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.shared.waiting.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::yield_now();
        }
        true
    }

    fn stop_bounded(&mut self) {
        if !self.owns_worker {
            return;
        }
        self.shared.signal_stop();
        let Some(handle) = self.thread.take() else {
            return;
        };
        if handle.thread().id() == thread::current().id() {
            return;
        }
        // Wait with a bounded deadline BEFORE joining so shutdown/Drop never
        // blocks indefinitely. If the worker does not exit in time, leave the
        // `loop_scheduler` slot occupied with `stop=true` and `ready=false` so
        // no competing worker can ever be attached against the same store.
        if self
            .shared
            .wait_finished_bounded(LOOP_SCHEDULER_STOP_TIMEOUT)
        {
            let _ = handle.join();
        }
    }

    pub fn stop_and_join(mut self) {
        self.stop_bounded();
    }
}

fn append_os_suffix(name: &OsStr, suffix: &str) -> OsString {
    let mut out = OsString::from(name);
    out.push(suffix);
    out
}

#[cfg(unix)]
fn is_private_dir(meta: &fs::Metadata) -> bool {
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.file_type().is_dir() && meta.uid() == uid && (meta.mode() & 0o077) == 0
}

#[cfg(unix)]
fn is_channel_dir(meta: &fs::Metadata) -> bool {
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.file_type().is_dir() && meta.uid() == uid && (meta.mode() & 0o022) == 0
}

#[cfg(unix)]
fn is_safe_owned_regular_file(meta: &fs::Metadata) -> bool {
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.file_type().is_file()
        && meta.uid() == uid
        && meta.nlink() == 1
        && (meta.mode() & 0o7777) == 0o600
}

#[cfg(unix)]
fn ensure_channel_dir(home: &Path, dir: &Path) -> bool {
    use std::os::unix::fs::DirBuilderExt;

    let Ok(rel) = dir.strip_prefix(home) else {
        return false;
    };
    let components: Vec<_> = rel.components().collect();
    if components.is_empty() {
        return false;
    }

    let mut cur = home.to_path_buf();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = idx + 1 == components.len();
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !is_channel_dir(&meta) {
                    return false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                if is_leaf {
                    builder.mode(0o700);
                }
                match builder.create(&cur) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        let Ok(meta) = fs::symlink_metadata(&cur) else {
                            return false;
                        };
                        if meta.file_type().is_symlink() || !is_channel_dir(&meta) {
                            return false;
                        }
                    }
                    Err(_) => return false,
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Resolves the isolated `loops.json` path for `rusterm daemon serve`.
/// Returns `None` for unknown/special channels (including `RUSTERM_HIVE_PREVIEW`),
/// empty/relative `HOME`, non-private directories, symlinked/hardlinked/non-regular
/// targets, or any custom socket whose store or directory overlaps the Release or
/// Preview data directories.
pub fn resolve_loop_store_path(socket: &Path) -> Option<PathBuf> {
    if std::env::var_os("RUSTERM_HIVE_PREVIEW").is_some() {
        return None;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    if home.as_os_str().is_empty() || !home.is_absolute() {
        return None;
    }
    let release_dir = home.join("Library/Application Support/rusterm");
    let preview_dir = home.join("Library/Application Support/rusterm-preview");
    let release_store = release_dir.join("loops.json");
    let preview_store = preview_dir.join("loops.json");

    // Compare against the true built-in default socket WITHOUT honoring
    // `RUSTERM_PTY_SOCKET`, so an env-overridden custom socket never maps to
    // the Release or Preview formal store.
    let true_default_sock = resolve_pty_socket_path(None);
    let candidate = if socket == true_default_sock {
        let dir = match crate::instance_name() {
            "rusterm" => &release_dir,
            "rusterm-preview" | "preview" => &preview_dir,
            _ => return None,
        };
        if !ensure_channel_dir(&home, dir) {
            return None;
        }
        dir.join("loops.json")
    } else {
        let name = socket.file_name()?;
        let parent = socket.parent().filter(|p| !p.as_os_str().is_empty())?;
        let parent_meta = fs::symlink_metadata(parent).ok()?;
        if parent_meta.file_type().is_symlink() {
            return None;
        }
        let canon_parent = parent.canonicalize().ok()?;
        let canon_parent_meta = fs::metadata(&canon_parent).ok()?;
        if !is_private_dir(&canon_parent_meta) {
            return None;
        }
        // Reject custom socket directories directly inside or aliased to either
        // formal channel data directory.
        for forbidden_dir in [&release_dir, &preview_dir] {
            if parent.starts_with(forbidden_dir) || canon_parent.starts_with(forbidden_dir) {
                return None;
            }
            if let Ok(cf) = forbidden_dir.canonicalize() {
                if canon_parent.starts_with(&cf) {
                    return None;
                }
            }
        }
        let store_name = append_os_suffix(name, ".loops.json");
        let norm_parent = parent
            .strip_prefix("/tmp")
            .map(|r| Path::new("/private/tmp").join(r))
            .unwrap_or_else(|_| parent.to_path_buf());
        let store_parent = if norm_parent == canon_parent {
            parent
        } else {
            &canon_parent
        };
        let candidate = store_parent.join(&store_name);
        let canon_candidate = canon_parent.join(&store_name);
        for forbidden in [&release_store, &preview_store] {
            if candidate == *forbidden || canon_candidate == *forbidden {
                return None;
            }
            if let Ok(cf) = forbidden.canonicalize() {
                if canon_candidate == cf {
                    return None;
                }
            }
        }
        candidate
    };

    match fs::symlink_metadata(&candidate) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
        Ok(meta) => {
            if meta.file_type().is_symlink() || !is_safe_owned_regular_file(&meta) {
                return None;
            }
            for forbidden in [&release_store, &preview_store] {
                if candidate != *forbidden {
                    if let Ok(fm) = fs::symlink_metadata(forbidden) {
                        if (meta.dev(), meta.ino()) == (fm.dev(), fm.ino()) {
                            return None;
                        }
                    }
                }
            }
        }
    }
    Some(candidate)
}

#[cfg(unix)]
fn acquire_store_lock(store_path: &Path) -> Option<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let name = store_path.file_name()?;
    let lock_path = store_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())?
        .join(append_os_suffix(name, ".lock"));
    match fs::symlink_metadata(&lock_path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
        Ok(meta) if meta.file_type().is_symlink() || !is_safe_owned_regular_file(&meta) => {
            return None
        }
        Ok(_) => {}
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .ok()?;
    if !is_safe_owned_regular_file(&file.metadata().ok()?) {
        return None;
    }
    // SAFETY: `file` is a valid open file descriptor owned by this process.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(file)
    } else {
        None
    }
}

impl Drop for LoopSchedulerHandle {
    fn drop(&mut self) {
        self.stop_bounded();
    }
}

struct SchedulerStore {
    inner: Arc<dyn crate::loops::LoopStore>,
    shared: Arc<LoopSchedulerShared>,
    save_failed: AtomicBool,
    save_count: AtomicU64,
}

impl crate::loops::LoopStore for SchedulerStore {
    fn save(&self, snapshot: &crate::loops::LoopSnapshot) -> Result<(), crate::loops::LoopError> {
        let res = self.inner.save(snapshot);
        if res.is_ok() {
            self.save_count.fetch_add(1, Ordering::AcqRel);
        } else {
            // Latch failure immediately (even when callers convert Err into
            // `Ok(Unknown)`), revoke `supports_loop_gate`, and signal stop.
            self.save_failed.store(true, Ordering::Release);
            self.shared.signal_stop();
        }
        res
    }

    fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
        self.inner.load()
    }
}

fn run_loop_scheduler(
    weak_state: std::sync::Weak<DaemonState>,
    shared: Arc<LoopSchedulerShared>,
    driver: &mut crate::loops::DaemonLoopDriver,
    store_ref: Arc<SchedulerStore>,
    clock: Arc<dyn crate::loops::LoopClock>,
) {
    use crate::loops::{AttemptSource, GateDecision, LoopStore, LoopTabPort};

    loop {
        let (start_gen, cmd_budget, should_stop) = shared.begin_cycle();
        if should_stop {
            break;
        }
        let mut stopped = false;
        for _ in 0..cmd_budget {
            let (next_cmd, should_stop) = shared.take_next_command();
            if should_stop {
                stopped = true;
                break;
            }
            let Some(cmd) = next_cmd else {
                break;
            };
            match cmd {
                LoopCommand::List {
                    caller,
                    tab_id,
                    reply,
                } => {
                    if shared.is_stopped() {
                        finish_loop_reply(&reply, Err("loop scheduler is stopping".into()));
                        stopped = true;
                        break;
                    }
                    let records = driver
                        .engine()
                        .list()
                        .iter()
                        .filter(|r| {
                            r.binding.channel == caller.channel
                                && r.binding.profile == caller.profile
                                && tab_id
                                    .as_deref()
                                    .is_none_or(|wanted| r.binding.tab_id == wanted)
                        })
                        .cloned()
                        .collect();
                    if shared.is_stopped() {
                        finish_loop_reply(&reply, Err("loop scheduler is stopping".into()));
                        stopped = true;
                        break;
                    }
                    finish_loop_reply(&reply, Ok(records));
                }
            }
        }
        if stopped {
            break;
        }
        let Some(state) = weak_state.upgrade() else {
            break;
        };
        if state.is_shutting_down() {
            break;
        }

        let now_ms = clock.now_ms();
        if shared.stop_requested() || state.is_shutting_down() {
            break;
        }
        // Collect candidate `(loop_id, binding)` entries without holding any daemon lock.
        let candidates: Vec<(String, crate::loops::LoopBinding)> = driver
            .engine()
            .list()
            .iter()
            .filter(|r| {
                !r.paused_individual
                    && !r.paused_by_global
                    && !r.pending_review
                    && r.next_due_ms <= now_ms
            })
            .map(|r| (r.id.clone(), r.binding.clone()))
            .collect();

        let mut delivered_any = false;
        let mut skipped_missing_tab = false;
        let mut reeval_after_stop = false;
        let mut seen_tabs = BTreeSet::new();
        let mut kept_watch_ids = BTreeSet::new();
        'deliver: for (cand_idx, (_loop_id, binding)) in candidates.iter().enumerate() {
            if shared.stop_requested() || state.is_shutting_down() {
                break 'deliver;
            }
            let tab_key = (
                binding.channel.clone(),
                binding.profile.clone(),
                binding.tab_id.clone(),
            );
            if !seen_tabs.insert(tab_key.clone()) {
                continue;
            }
            let Some(session) = state.find_unique_session_by_binding(binding) else {
                skipped_missing_tab = true;
                continue;
            };
            let session_id = session.id;
            let session_ref = Arc::clone(&session);
            let port = ManagedLoopTabPort {
                session,
                owns_lock: Mutex::new(false),
                stop_flag: Some(Arc::clone(&shared.stop_flag)),
                delivery_auth_guard: Mutex::new(None),
            };
            let obs = port.observe();
            if shared.stop_requested() || state.is_shutting_down() {
                break 'deliver;
            }
            let before_meta: Vec<(String, u64, Option<String>)> = driver
                .engine()
                .list()
                .iter()
                .filter(|r| {
                    r.binding.channel == obs.channel
                        && r.binding.profile == obs.profile
                        && r.binding.tab_id == obs.tab_id
                })
                .map(|r| (r.id.clone(), r.missed_count, r.waiting_reason.clone()))
                .collect();
            let Ok(decisions) = driver.engine_mut().on_tick_with_watch(now_ms, &obs) else {
                continue;
            };
            let had_stop = decisions
                .iter()
                .any(|(_, d, _)| matches!(d, GateDecision::Stop { .. }));
            let mut allow_id: Option<String> = None;
            for (decided_id, decision, _) in &decisions {
                if allow_id.is_none() && matches!(decision, GateDecision::Allow { .. }) {
                    allow_id = Some(decided_id.clone());
                }
            }
            let watch_kind = decisions
                .iter()
                .find_map(|(_, d, w)| {
                    matches!(d, GateDecision::Wait { .. })
                        .then_some(*w)
                        .filter(|w| *w != crate::loops::WaitWatch::None)
                })
                .unwrap_or(crate::loops::WaitWatch::None);
            let wait_changed = driver
                .engine()
                .list()
                .iter()
                .filter(|r| {
                    r.binding.channel == obs.channel
                        && r.binding.profile == obs.profile
                        && r.binding.tab_id == obs.tab_id
                })
                .any(|r| {
                    before_meta
                        .iter()
                        .find(|(id, _, _)| id == &r.id)
                        .is_some_and(|(_, m, w)| *m != r.missed_count || w != &r.waiting_reason)
                });
            if let Some(decided_id) = allow_id {
                shared.remove_input_watch(session_id);
                if shared.stop_requested() || state.is_shutting_down() {
                    break 'deliver;
                }
                let was_active = driver.engine().get(&decided_id).is_some_and(|r| {
                    !r.paused_individual && !r.paused_by_global && !r.pending_review
                });
                let saves_before = store_ref.save_count.load(Ordering::Acquire);
                let (run_res, wait_watch) = driver.deliver_due_once_with_watch_flag(
                    &decided_id,
                    AttemptSource::Scheduled,
                    now_ms,
                    &port,
                );
                let saved_during_delivery =
                    store_ref.save_count.load(Ordering::Acquire) > saves_before;
                if store_ref.save_failed.load(Ordering::Acquire) {
                    shared.signal_stop();
                    break 'deliver;
                }
                match run_res {
                    Ok(_) => {
                        delivered_any = true;
                        // At most one delivery per wake cycle, then re-evaluate fresh `now_ms`.
                        break 'deliver;
                    }
                    Err(_) => {
                        // If `begin_delivery` skipped saving because the second-observe
                        // Wait record itself was unchanged, still persist any earlier
                        // `on_tick` Stop/Wait changes from this same cycle.
                        if !saved_during_delivery
                            && (had_stop || wait_changed)
                            && store_ref.save(&driver.engine().snapshot()).is_err()
                        {
                            shared.signal_stop();
                            break 'deliver;
                        }
                        // If the second gate transitioned this loop from active to
                        // durably Stopped and another due loop shares this tab,
                        // allow one re-evaluation of the tab through the full gate.
                        let stopped_now = was_active
                            && saved_during_delivery
                            && !store_ref.save_failed.load(Ordering::Acquire)
                            && matches!(run_res, Err(crate::loops::LoopError::BindingChanged))
                            && driver.engine().get(&decided_id).is_some_and(|r| {
                                r.paused_individual
                                    && r.attempts.last().is_some_and(|a| {
                                        a.outcome == crate::loops::AttemptOutcome::Stopped
                                    })
                            });
                        if stopped_now {
                            let has_due_sibling = driver.engine().list().iter().any(|r| {
                                r.id != decided_id
                                    && !r.paused_individual
                                    && !r.paused_by_global
                                    && !r.pending_review
                                    && r.next_due_ms <= now_ms
                                    && r.binding.channel == obs.channel
                                    && r.binding.profile == obs.profile
                                    && r.binding.tab_id == obs.tab_id
                            });
                            if has_due_sibling {
                                seen_tabs.remove(&tab_key);
                                let later_on_same_tab =
                                    candidates[cand_idx + 1..].iter().any(|(_, b)| {
                                        b.channel == obs.channel
                                            && b.profile == obs.profile
                                            && b.tab_id == obs.tab_id
                                    });
                                if !later_on_same_tab {
                                    reeval_after_stop = true;
                                }
                            }
                        }
                        // For any typed Wait condition reported by the second-observe
                        // evaluation, register the one-shot watch FIRST, then re-check
                        // the cheap predicate so a change racing inside `store.save()`
                        // never misses a wakeup (and unrelated Waits never spin).
                        let still_active = driver.engine().get(&decided_id).is_some_and(|r| {
                            !r.paused_individual && !r.paused_by_global && !r.pending_review
                        });
                        if still_active && wait_watch != crate::loops::WaitWatch::None {
                            let watch_gen = shared.set_loop_watch(session_id, wait_watch);
                            kept_watch_ids.insert(session_id);
                            if is_loop_watch_satisfied(&session_ref, wait_watch) {
                                shared.fire_input_watch_if_gen(session_id, watch_gen);
                            }
                        }
                        continue 'deliver;
                    }
                }
            }
            if watch_kind != crate::loops::WaitWatch::None {
                // Register one-shot watch FIRST, then re-check the cheap typed
                // predicate without holding `wake_state` or daemon locks so a
                // change racing with registration never misses a wake.
                // A sibling `GateDecision::Stop` on the same tab must NOT
                // suppress watching a remaining valid `Wait` loop.
                let watch_gen = shared.set_loop_watch(session_id, watch_kind);
                kept_watch_ids.insert(session_id);
                if is_loop_watch_satisfied(&session_ref, watch_kind) {
                    shared.fire_input_watch_if_gen(session_id, watch_gen);
                }
            } else {
                shared.remove_input_watch(session_id);
            }
            if (had_stop || wait_changed) && store_ref.save(&driver.engine().snapshot()).is_err() {
                // Fail closed on persistence error: stop conservatively, never blind-resend.
                shared.signal_stop();
                break 'deliver;
            }
        }
        if !delivered_any {
            shared.retain_input_watches(&kept_watch_ids);
            if reeval_after_stop && !store_ref.save_failed.load(Ordering::Acquire) {
                shared.notify();
            }
        }
        if store_ref.save_failed.load(Ordering::Acquire)
            || shared.stop_requested()
            || state.is_shutting_down()
        {
            break;
        }

        shared
            .loop_count
            .store(driver.engine().list().len(), Ordering::Release);
        let has_active = driver
            .engine()
            .list()
            .iter()
            .any(|r| !r.paused_individual && !r.paused_by_global && !r.pending_review);
        shared.has_active_loops.store(has_active, Ordering::Release);
        let after_ms = clock.now_ms();
        let next_wake = if skipped_missing_tab && !delivered_any {
            // Do not spin at 1ms when a due loop's tab is temporarily absent;
            // wait for the next future due time (if any) or an event wakeup
            // (`bump_status_notifier` / `wake()`).
            driver
                .engine()
                .list()
                .iter()
                .filter(|r| {
                    !r.paused_individual
                        && !r.paused_by_global
                        && !r.pending_review
                        && r.next_due_ms > after_ms
                })
                .map(|r| r.next_due_ms)
                .min()
        } else {
            driver.engine().next_wake_ms(after_ms)
        };
        drop(state);

        let mut ws = shared
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ws.stop {
            break;
        }
        if ws.gen != start_gen {
            // An event or clock wakeup arrived during this cycle; re-evaluate immediately.
            shared.wake_count.fetch_add(1, Ordering::AcqRel);
            continue;
        }
        #[cfg(test)]
        shared.waiting.store(true, Ordering::Release);
        match next_wake {
            None => {
                // Empty store or all loops paused/pending_review: sleep until next event.
                ws = shared.cv.wait(ws).unwrap_or_else(PoisonError::into_inner);
            }
            Some(due_ms) => {
                let wait_ms = due_ms.saturating_sub(clock.now_ms()).max(1);
                ws = shared
                    .cv
                    .wait_timeout(ws, Duration::from_millis(wait_ms))
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
        #[cfg(test)]
        shared.waiting.store(false, Ordering::Release);
        if ws.stop {
            break;
        }
        shared.wake_count.fetch_add(1, Ordering::AcqRel);
    }
    shared.mark_finished();
}

impl Default for DaemonState {
    fn default() -> Self {
        Self::new()
    }
}

impl DaemonState {
    pub fn new() -> Self {
        Self {
            hive: crate::hive::Service::default(),
            hive_socket: std::sync::OnceLock::new(),
            sessions: Mutex::new(BTreeMap::new()),
            next_id: AtomicU64::new(0),
            started_at: Instant::now(),
            layout: Mutex::new(None),
            status_notifier: Arc::new((Mutex::new(0), Condvar::new())),
            listeners: Mutex::new(Vec::new()),
            subscribers: Mutex::new(Vec::new()),
            rush_dirs: rush_bridge::default_dirs(),
            rush: Mutex::new(None),
            latest_telemetry: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            stop_began: (Mutex::new(()), Condvar::new()),
            #[cfg(test)]
            stop_looks: AtomicU64::new(0),
            accepting: Mutex::new(Vec::new()),
            stopping: Mutex::new(false),
            opening: RwLock::new(()),
            closing: Mutex::new(Vec::new()),
            loop_scheduler: Mutex::new(None),
        }
    }

    /// Returns a `(Mutex<u64>, Condvar)` pair whose monotonic version counter
    /// increments and calls `notify_all()` on every session open, close,
    /// OSC 7501 status transition, process exit, folder/branch change, and
    /// daemon shutdown.
    pub fn status_notifier(&self) -> Arc<(Mutex<u64>, Condvar)> {
        Arc::clone(&self.status_notifier)
    }

    /// Registers an in-process listener for [`DaemonEvent`] notifications.
    pub fn add_event_listener(&self, listener: DaemonEventListener) {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(listener);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Returns when a stop has begun, also one that began before this call.
    fn wait_until_stopping(&self) {
        let (lock, began) = &self.stop_began;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            #[cfg(test)]
            self.stop_looks.fetch_add(1, Ordering::Relaxed);
            if self.is_shutting_down() {
                return;
            }
            guard = began.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    pub fn hello_info(&self) -> HelloInfo {
        let session_count = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        HelloInfo {
            protocol_version: DAEMON_PROTOCOL_VERSION,
            daemon_pid: std::process::id(),
            uptime_secs: self.uptime_secs(),
            session_count,
            supports_atomic_delivery: true,
            supports_delivery_auth: true,
            supports_loop_gate: self.is_loop_scheduler_ready(),
            supports_human_command_steps: true,
        }
    }

    pub fn status(&self) -> DaemonStatus {
        DaemonStatus {
            protocol_version: DAEMON_PROTOCOL_VERSION,
            daemon_pid: std::process::id(),
            uptime_secs: self.uptime_secs(),
            sessions: self.list_sessions(),
            layout: self.layout(),
        }
    }

    /// The terminal that the request with the mark `asked` started.
    fn started_by(&self, asked: &str) -> Option<SessionId> {
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = |s: &&Arc<ManagedSession>| s.asked.as_deref() == Some(asked);
        sessions.values().find(mine).map(|s| s.id)
    }

    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        // What a tab says of itself is asked without the lock of them all.
        let all: Vec<_> = {
            let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            sessions.values().cloned().collect()
        };
        all.iter().map(|s| s.info()).collect()
    }

    pub fn get_session_info(&self, id: SessionId) -> Option<SessionInfo> {
        self.get_managed(id).map(|s| s.info())
    }

    pub fn get_transport(&self, id: SessionId) -> Option<Arc<dyn SessionTransport>> {
        self.get_managed(id)
            .map(|s| s.transport.clone() as Arc<dyn SessionTransport>)
    }

    /// Records the source tab's question panel state for loop safety gates.
    #[cfg(test)]
    pub(crate) fn set_loop_question_state(
        &self,
        id: SessionId,
        state: crate::loops::QuestionState,
    ) {
        if let Some(session) = self.get_managed(id) {
            session.set_question_state(state);
            self.bump_status_notifier();
        }
    }

    pub(crate) fn session_live_job(&self, id: SessionId) -> Option<(u32, u64)> {
        self.get_managed(id)?
            .transport
            .terminal()
            .loop_status_snapshot(None)
            .and_then(|s| Some((s.job_id?, s.job_generation?)))
    }

    pub(crate) fn is_session_asking(&self, id: SessionId) -> bool {
        self.get_managed(id).is_some_and(|session| {
            matches!(
                *session
                    .question_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
                crate::loops::QuestionState::OpenHere
            )
        })
    }

    /// Returns a [`crate::loops::LoopTabPort`] backed by the real
    /// [`ManagedSession`] and its per-tab delivery guard.
    #[cfg(test)]
    pub(crate) fn loop_tab_port(&self, id: SessionId) -> Option<ManagedLoopTabPort> {
        self.get_managed(id).map(|session| ManagedLoopTabPort {
            session,
            owns_lock: Mutex::new(false),
            stop_flag: None,
            delivery_auth_guard: Mutex::new(None),
        })
    }

    /// Applies an authoritative `AskingChanged` snapshot from the window.
    /// `None` (disconnected/unreceived) fails closed as `Unverifiable`.
    pub(crate) fn apply_asking_snapshot(&self, sessions: Option<&[SessionId]>) {
        let all: Vec<Arc<ManagedSession>> = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for session in all {
            let next = match sessions {
                None => crate::loops::QuestionState::Unverifiable,
                Some(asking) if asking.contains(&session.id) => {
                    crate::loops::QuestionState::OpenHere
                }
                Some(_) => crate::loops::QuestionState::None,
            };
            session.set_question_state(next);
        }
        self.bump_status_notifier();
    }

    /// Installs a private live conversation producer hook (never exposed over RPC).
    #[cfg(test)]
    pub(crate) fn set_test_after_control_paste_hook(
        &self,
        id: SessionId,
        hook: Option<Box<dyn FnOnce() + Send>>,
    ) {
        if let Some(session) = self.get_managed(id) {
            session.transport.set_test_after_control_paste_hook(hook);
        }
    }

    /// Injects a synthetic OSC 7501 status report into a test-owned session
    /// without exposing `ManagedSession` or modifying any production API.
    #[cfg(test)]
    pub(crate) fn test_apply_osc_status(
        &self,
        id: SessionId,
        body: &str,
        sender_pgid: Option<i32>,
    ) {
        let session = self.get_managed(id).expect("test session");
        session
            .transport
            .terminal()
            .test_apply_osc_status(body, sender_pgid);
    }

    #[cfg(test)]
    pub(crate) fn test_dispatch_write_user(
        self: &Arc<Self>,
        id: SessionId,
        bytes: &[u8],
    ) -> DaemonResponse {
        dispatch_request(
            self,
            DaemonRequest::WriteUser {
                id,
                bytes_b64: BASE64.encode(bytes),
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn set_loop_conversation_producer(
        &self,
        id: SessionId,
        producer: Option<LoopConversationProducer>,
    ) {
        if let Some(session) = self.get_managed(id) {
            *session
                .conversation_producer
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = producer;
        }
    }

    /// Records the trusted active conversation ID for a session (`None` fails closed).
    #[cfg(test)]
    pub(crate) fn set_loop_conversation_id(&self, id: SessionId, conversation_id: Option<String>) {
        if let Some(session) = self.get_managed(id) {
            *session
                .conversation_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = conversation_id;
            self.bump_status_notifier();
        }
    }

    /// Attempts to acquire the exclusive per-tab RAII delivery lock shared
    /// with loops and daemon deliveries. Automatically released on drop.
    pub(crate) fn try_acquire_loop_delivery_lock(
        &self,
        id: SessionId,
    ) -> Option<LoopDeliveryGuard> {
        let session = self.get_managed(id)?;
        let mut held = session
            .loop_delivery_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *held || !session.can_acquire_delivery_lock() {
            return None;
        }
        *held = true;
        drop(held);
        Some(LoopDeliveryGuard { session })
    }

    pub fn save_layout(&self, layout: DaemonLayout) {
        *self.layout.lock().unwrap_or_else(PoisonError::into_inner) = Some(layout);
    }

    pub fn layout(&self) -> Option<DaemonLayout> {
        self.layout
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn get_managed(&self, id: SessionId) -> Option<Arc<ManagedSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    fn is_loop_scheduler_ready(&self) -> bool {
        if self.is_shutting_down() {
            return false;
        }
        let sched = self
            .loop_scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(sched) = sched else {
            return false;
        };
        if !sched.ready.load(Ordering::Acquire) {
            return false;
        }
        let ws = sched
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        !ws.stop && !ws.finished
    }

    fn find_unique_session_by_binding(
        &self,
        binding: &crate::loops::LoopBinding,
    ) -> Option<Arc<ManagedSession>> {
        if binding.channel != crate::instance_name() {
            return None;
        }
        let matches: Vec<Arc<ManagedSession>> = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|s| {
                s.origin == SessionOrigin::TrustedDirect
                    && s.binding.profile_id == binding.profile
                    && s.tab_id == binding.tab_id
            })
            .cloned()
            .collect();
        if matches.len() == 1 {
            matches.into_iter().next()
        } else {
            None
        }
    }

    /// Attaches the single-writer loop scheduler backed by `store_path`,
    /// holding an exclusive cross-process `flock` on `<store_path>.lock` for
    /// the entire lifetime of the worker thread. Fails closed (keeps
    /// `supports_loop_gate = false`) if the path is unsafe, symlinked, or
    /// locked by another daemon process.
    pub fn attach_loop_scheduler_with_lock(
        self: &Arc<Self>,
        store_path: &Path,
        clock: Arc<dyn crate::loops::LoopClock>,
    ) -> Option<LoopSchedulerHandle> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;

            match fs::symlink_metadata(store_path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return None,
                Ok(meta) if meta.file_type().is_symlink() || !is_safe_owned_regular_file(&meta) => {
                    return None
                }
                Ok(_) => {
                    let f = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(store_path)
                        .ok()?;
                    if !is_safe_owned_regular_file(&f.metadata().ok()?) {
                        return None;
                    }
                }
            }
        }
        #[cfg(not(unix))]
        match fs::symlink_metadata(store_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                return None
            }
            Ok(_) => {}
        }
        let store_lock = acquire_store_lock(store_path)?;
        let store: Arc<dyn crate::loops::LoopStore> =
            Arc::new(crate::loops::FileLoopStore::new(store_path));
        Some(self.attach_loop_scheduler_inner(store, clock, Some(store_lock)))
    }

    /// Attaches at most one single-writer, `Condvar`-driven loop scheduler to
    /// this daemon. Recovers any persisted `InFlight` attempt immediately as
    /// `UnknownAfterCrash` (`pending_review = true`) and persists the recovered
    /// snapshot before marking `supports_loop_gate` ready.
    #[cfg(test)]
    pub(crate) fn attach_loop_scheduler(
        self: &Arc<Self>,
        store: Arc<dyn crate::loops::LoopStore>,
        clock: Arc<dyn crate::loops::LoopClock>,
    ) -> LoopSchedulerHandle {
        self.attach_loop_scheduler_inner(store, clock, None)
    }

    fn attach_loop_scheduler_inner(
        self: &Arc<Self>,
        store: Arc<dyn crate::loops::LoopStore>,
        clock: Arc<dyn crate::loops::LoopClock>,
        store_lock: Option<fs::File>,
    ) -> LoopSchedulerHandle {
        // Claim the single scheduler slot BEFORE any store load/save or worker
        // spawn so concurrent callers never touch `store` or stop the winner.
        let shared = Arc::new(LoopSchedulerShared {
            wake_state: Mutex::new(LoopWakeState {
                gen: 0,
                stop: false,
                finished: false,
                commands: VecDeque::new(),
            }),
            cv: Condvar::new(),
            stop_flag: Arc::new(AtomicBool::new(false)),
            has_input_watches: AtomicBool::new(false),
            input_watches: Mutex::new(InputClearWatches::default()),
            loop_count: AtomicUsize::new(0),
            has_active_loops: AtomicBool::new(false),
            wake_count: AtomicU64::new(0),
            #[cfg(test)]
            waiting: AtomicBool::new(false),
            // Stay false until recovery, store save, AND worker spawn all succeed.
            ready: AtomicBool::new(false),
        });
        {
            let mut slot = self
                .loop_scheduler
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = slot.as_ref() {
                return LoopSchedulerHandle {
                    shared: Arc::clone(existing),
                    thread: None,
                    owns_worker: false,
                };
            }
            *slot = Some(Arc::clone(&shared));
        }

        // No daemon or scheduler lock is held across store I/O or thread spawn.
        let mut engine = crate::loops::LoopEngine::new();
        let mut recovered_ok = false;
        if let Ok(loaded) = store.load() {
            if let Some(warning) = loaded.warning.as_deref() {
                eprintln!("{DAEMON}: {warning}");
            }
            let had_in_flight = loaded.snapshot.records.iter().any(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == crate::loops::AttemptOutcome::InFlight)
            });
            if engine.recover_after_restart(loaded.snapshot).is_ok() {
                recovered_ok = if had_in_flight {
                    store.save(&engine.snapshot()).is_ok()
                } else {
                    true
                };
            }
        }
        shared
            .loop_count
            .store(engine.list().len(), Ordering::Release);
        let has_active = engine
            .list()
            .iter()
            .any(|r| !r.paused_individual && !r.paused_by_global && !r.pending_review);
        shared.has_active_loops.store(has_active, Ordering::Release);

        // If recovery or initial persistence failed, do NOT spawn any worker
        // and keep `supports_loop_gate` false.
        if !recovered_ok || self.is_shutting_down() {
            shared.signal_stop();
            shared.mark_finished();
            return LoopSchedulerHandle {
                shared,
                thread: None,
                owns_worker: true,
            };
        }

        let weak_state = Arc::downgrade(self);
        let shared_bg = Arc::clone(&shared);
        let sched_store = Arc::new(SchedulerStore {
            inner: store,
            shared: Arc::clone(&shared),
            save_failed: AtomicBool::new(false),
            save_count: AtomicU64::new(0),
        });
        let store_ref = Arc::clone(&sched_store);
        let driver_store: Arc<dyn crate::loops::LoopStore> = sched_store;
        let mut driver = crate::loops::DaemonLoopDriver::new(engine, driver_store);
        let thread = thread::Builder::new()
            .name("rustermd-loop-scheduler".into())
            .spawn(move || {
                // Keep exclusive cross-process store lock alive until worker exits.
                let _store_lock = store_lock;
                run_loop_scheduler(weak_state, shared_bg, &mut driver, store_ref, clock);
            })
            .ok();
        if thread.is_some() && !self.is_shutting_down() {
            let ws = shared
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !ws.stop && !ws.finished {
                shared.ready.store(true, Ordering::Release);
            }
        } else {
            shared.signal_stop();
            if thread.is_none() {
                shared.mark_finished();
            }
        }
        LoopSchedulerHandle {
            shared,
            thread,
            owns_worker: true,
        }
    }

    fn maybe_notify_loop_input_clear(&self, id: SessionId) {
        let sched = self
            .loop_scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(sched) = sched else {
            return;
        };
        if !sched.has_input_watches.load(Ordering::Acquire) || sched.stop_requested() {
            return;
        }
        let Some(watch) = sched.input_watch(id) else {
            return;
        };
        let Some(session) = self.get_managed(id) else {
            sched.remove_input_watch_if_gen(id, watch.gen);
            return;
        };
        if is_loop_watch_satisfied(&session, watch.kind) {
            sched.fire_input_watch_if_gen(id, watch.gen);
        }
    }

    fn bump_status_notifier(&self) {
        let (lock, cv) = &*self.status_notifier;
        let mut version = lock.lock().unwrap_or_else(PoisonError::into_inner);
        *version = version.wrapping_add(1);
        cv.notify_all();
        if let Some(sched) = self
            .loop_scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            if sched.has_active_loops.load(Ordering::Acquire) {
                sched.notify();
            }
        }
    }

    fn emit_event(&self, event: DaemonEvent) {
        let listeners: Vec<DaemonEventListener> = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for listener in listeners {
            listener(event.clone());
        }
    }

    fn wake_subscribers(&self, id: SessionId) {
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        subs.retain(|sub| {
            let closed = sub
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .closed;
            if !closed {
                sub.wake_session(id);
            }
            !closed
        });
    }

    fn push_telemetry_to_subscribers(&self, snap: TelemetrySnapshot) {
        *self
            .latest_telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(snap.clone());
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        subs.retain(|sub| {
            let closed = sub
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .closed;
            if !closed {
                sub.push_telemetry(snap.clone());
            }
            !closed
        });
    }

    fn ensure_rush_bridge(self: &Arc<Self>, rush_program: &Path) {
        let mut guard = self.rush.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        let Some(dirs) = self.rush_dirs.clone() else {
            eprintln!("{CLI}: rush shims unavailable: HOME is not set");
            return;
        };
        if let Ok(bridge) = RushBridge::start_with(
            rush_program.to_path_buf(),
            dirs,
            rush_bridge::REPAIR_INTERVAL,
            move |snap| {
                if let Some(state) = weak.upgrade() {
                    state.push_telemetry_to_subscribers(snap);
                }
            },
        ) {
            *guard = Some(bridge);
        }
    }

    /// Spawns a new PTY session owned by `rustermd` from an in-process trusted caller.
    pub fn spawn_session(
        self: &Arc<Self>,
        req: SpawnSessionRequest,
    ) -> Result<SessionInfo, String> {
        self.spawn_session_with_origin(req, SessionOrigin::TrustedDirect)
    }

    fn spawn_session_with_origin(
        self: &Arc<Self>,
        req: SpawnSessionRequest,
        origin: SessionOrigin,
    ) -> Result<SessionInfo, String> {
        let opening = self.opening.read().unwrap_or_else(PoisonError::into_inner);
        if self.is_shutting_down() {
            return Err(concat!(crate::names::daemon!(), " is shutting down").to_owned());
        }
        let id = self.next_id.fetch_add(1, Ordering::AcqRel);
        let mut options = req.options.into_spawn_options();
        if !req.binding.valid() {
            return Err("Invalid profile binding".into());
        }
        if options.colors.is_none() {
            options.colors = Some(DefaultColors {
                foreground: (
                    look::TERMINAL_FOREGROUND.0,
                    look::TERMINAL_FOREGROUND.1,
                    look::TERMINAL_FOREGROUND.2,
                ),
                background: (
                    look::TERMINAL_BACKGROUND.0,
                    look::TERMINAL_BACKGROUND.1,
                    look::TERMINAL_BACKGROUND.2,
                ),
            });
        }
        // Unconditionally inject Rusterm session identity & control socket env.
        // A CLI launched in a tab should submit to the daemon owning that tab,
        // even when it was started with --socket or inherit_env is false.
        if let Some(socket) = self.hive_socket.get().filter(|_| crate::hive::enabled()) {
            let path = std::path::absolute(socket).map_err(|error| error.to_string())?;
            for key in [
                crate::names::var!("PTY_SOCKET"),
                crate::names::var!("TAB_PTY_SOCKET"),
            ] {
                options
                    .env
                    .push((key.into(), path.clone().into_os_string()));
            }
        }
        if !options
            .env
            .iter()
            .any(|(k, _)| k == crate::names::var!("SOCKET"))
        {
            options.env.push((
                crate::names::var!("SOCKET").into(),
                transport::default_control_socket_path().into_os_string(),
            ));
        }
        crate::record_tab_owner(&mut options.env);
        options.env.push((
            crate::names::var!("WORKSPACE").into(),
            req.workspace.clone().into(),
        ));
        options.env.push((
            crate::names::var!("SESSION_ID").into(),
            id.to_string().into(),
        ));
        // The window names its tab; a request without a name gets one here.
        let tab_id = options
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == crate::tab_id::VARIABLE)
            .and_then(|(_, v)| v.to_str().and_then(crate::tab_id::normalized))
            .unwrap_or_else(crate::tab_id::new);
        crate::tab_id::set_in(&mut options.env, &tab_id);

        if !req.fallback && rush_bridge::is_rush_program(&options.program) {
            self.ensure_rush_bridge(&options.program);
            if let Some(bridge) = self
                .rush
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                let rush = options.program.clone();
                if let Err(err) = bridge.prepare_session(&rush, id, &mut options) {
                    eprintln!("{CLI}: rush shims unavailable: {err}");
                }
            }
        }

        crate::start_hook::mark(&mut options, id);

        let fallback = req.fallback.then(|| options.program.clone());
        req.binding.prepare_shell(&mut options)?;
        let start_dir = fs::canonicalize(&options.cwd).unwrap_or_else(|_| options.cwd.clone());
        let start_branch = git_head::branch_for(&start_dir);
        let folder = Arc::new(Mutex::new(start_dir));
        let branch = Arc::new(Mutex::new(start_branch));
        let pid_atomic = Arc::new(AtomicU32::new(0));

        let limiter_err = |err: io::Error| format!("cannot start limiter thread: {err}");

        // 16.67ms (60 Hz) output frame coalescing per session.
        let output_limiter = Arc::new(
            wake::Limiter::new(wake::INTERVAL, {
                let weak = Arc::downgrade(self);
                move || {
                    if let Some(state) = weak.upgrade() {
                        state.maybe_notify_loop_input_clear(id);
                        state.wake_subscribers(id);
                        state.emit_event(DaemonEvent::Output { id });
                    }
                }
            })
            .map_err(limiter_err)?,
        );

        let status_limiter = Arc::new(
            wake::Limiter::new(STATUS_INTERVAL, {
                let weak = Arc::downgrade(self);
                move || {
                    if let Some(state) = weak.upgrade() {
                        let (exit, status) = state
                            .get_managed(id)
                            .map(|s| s.transport.program_status())
                            .unwrap_or((None, None));
                        state.bump_status_notifier();
                        state.wake_subscribers(id);
                        state.emit_event(DaemonEvent::StatusChanged { id, exit, status });
                    }
                }
            })
            .map_err(limiter_err)?,
        );

        let folder_limiter = Arc::new(
            wake::Limiter::new(folder::INTERVAL, {
                let weak = Arc::downgrade(self);
                let folder = Arc::clone(&folder);
                let branch = Arc::clone(&branch);
                let pid = Arc::clone(&pid_atomic);
                move || {
                    let mut last_dir = folder.lock().unwrap_or_else(PoisonError::into_inner);
                    let Some(now_dir) = folder::of_process(pid.load(Ordering::SeqCst)) else {
                        return;
                    };
                    let next_branch = git_head::branch_for(&now_dir);
                    let mut last_branch = branch.lock().unwrap_or_else(PoisonError::into_inner);
                    if *last_dir != now_dir || *last_branch != next_branch {
                        *last_dir = now_dir.clone();
                        *last_branch = next_branch.clone();
                        drop(last_branch);
                        drop(last_dir);
                        if let Some(state) = weak.upgrade() {
                            state.bump_status_notifier();
                            state.wake_subscribers(id);
                            state.emit_event(DaemonEvent::FolderChanged {
                                id,
                                folder: now_dir,
                                branch: next_branch,
                            });
                        }
                    }
                }
            })
            .map_err(limiter_err)?,
        );

        let out_cb = Arc::clone(&output_limiter);
        let dir_cb = Arc::clone(&folder_limiter);
        let status_cb = Arc::clone(&status_limiter);
        let exited_weak = Arc::downgrade(self);

        let terminal = Terminal::spawn_watched(
            options,
            move || out_cb.request(),
            move |process| {
                pid_atomic.store(process, Ordering::SeqCst);
                dir_cb.request();
            },
            move || {
                if let Some(state) = exited_weak.upgrade() {
                    let (exit, status) = state
                        .get_managed(id)
                        .map(|s| s.transport.program_status())
                        .unwrap_or((None, None));
                    state.bump_status_notifier();
                    state.wake_subscribers(id);
                    state.emit_event(DaemonEvent::StatusChanged { id, exit, status });
                }
            },
            move || status_cb.request(),
        )
        .map_err(|err| err.to_string())?;

        let transport = Arc::new(InProcessTransport::new(terminal));
        let child_born_us = transport.pid().and_then(proc_pid_start_us);
        let os_adapter =
            crate::loops::OsConversationAdapter::new(crate::loops::default_os_evidence_query());
        let default_producer: LoopConversationProducer = Arc::new(move |live_job| {
            let job = live_job?;
            os_adapter.resolve_for_job(job, None)
        });
        let managed = Arc::new(ManagedSession {
            id,
            tab_id,
            origin,
            daemon_state: Arc::downgrade(self),
            child_born_us,
            asked: req.asked,
            workspace: req.workspace.clone(),
            binding: req.binding,
            fallback,
            folder,
            branch,
            last_resize: Mutex::new(None),
            question_state: Mutex::new(crate::loops::QuestionState::Unverifiable),
            question_clear_epoch: Arc::new(AtomicU64::new(0)),
            conversation_id: Mutex::new(None),
            conversation_producer: Mutex::new(Some(default_producer)),
            loop_delivery_active: Mutex::new(false),
            loop_delivery_held: Mutex::new(false),
            delivered_input_seq: AtomicU64::new(0),
            buffered_human_keys: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            before_unheld_write_hook: Mutex::new(None),
            #[cfg(test)]
            after_enter_submit_hook: Mutex::new(None),
            #[cfg(test)]
            on_confirm_poll_snapshot_hook: Mutex::new(None),
            #[cfg(test)]
            on_delivery_look_hook: Mutex::new(None),
            #[cfg(test)]
            on_after_delivery_paste_hook: Mutex::new(None),
            transport,
            _output_limiter: output_limiter,
            _status_limiter: status_limiter,
            _folder_limiter: folder_limiter,
        });
        let info = managed.info();
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, managed);
        drop(opening);
        self.bump_status_notifier();
        self.emit_event(DaemonEvent::SessionOpened {
            id,
            workspace: req.workspace,
        });
        Ok(info)
    }

    /// Resizes a session with `(cols, rows, cell_w, cell_h)` deduplication so
    /// repeated identical sizes never send spurious `SIGWINCH`.
    pub fn resize_session(
        &self,
        id: SessionId,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
    ) -> io::Result<bool> {
        let session = self.get_managed(id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("unknown session {id}"))
        })?;
        let next = (cols, rows, cell_w, cell_h);
        let mut last = session
            .last_resize
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *last == Some(next) {
            return Ok(false);
        }
        session.transport.resize(cols, rows, cell_w, cell_h)?;
        *last = Some(next);
        Ok(true)
    }

    /// Terminates and removes a single session.
    pub fn close_session(&self, id: SessionId) {
        // Held from before the removal: a stop that no longer finds the
        // session in the map finds its thread here.
        let mut closing = self.closing.lock().unwrap_or_else(PoisonError::into_inner);
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(session) = removed {
            session.transport.terminate();
            closing.retain(|thread| !thread.is_finished());
            let ending = Arc::clone(&session);
            match thread::Builder::new()
                .name("rustermd-close".into())
                .spawn(move || ending.transport.wait())
            {
                Ok(thread) => closing.push(thread),
                Err(_) => session.transport.wait(),
            }
            drop(closing);
            if let Some(sched) = self
                .loop_scheduler
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                sched.remove_input_watch(id);
            }
            self.bump_status_notifier();
            self.emit_event(DaemonEvent::SessionClosed { id });
        }
    }

    pub fn telemetry_snapshot(&self) -> Option<TelemetrySnapshot> {
        self.latest_telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_telemetry_open(&self, open: bool) {
        if let Some(bridge) = self
            .rush
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            bridge.set_panel_open(open);
        }
    }

    pub fn set_gate(&self, limit: usize) {
        if let Some(bridge) = self
            .rush
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            bridge.set_gate(limit);
        }
    }

    pub fn set_debug(&self, session_id: &str, enabled: bool) {
        if let Some(bridge) = self
            .rush
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            bridge.set_debug(session_id, enabled);
        }
    }

    pub fn reset_stats(&self) {
        if let Some(bridge) = self
            .rush
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            bridge.reset_stats();
        }
    }

    /// Updates Auto-Ask nudge enabled state (global default and per-session
    /// effective overrides) and broadcasts to attached listeners (`auto_nudge`).
    pub fn set_auto_nudge(&self, global: Option<bool>, sessions: Vec<(SessionId, bool)>) {
        self.emit_event(DaemonEvent::AutoNudgeConfigChanged { global, sessions });
    }

    /// Says which tabs have a panel of a question in the window: Auto-Ask
    /// and same-conversation loops leave them alone.
    pub fn set_asking(&self, sessions: Vec<SessionId>) {
        self.apply_asking_snapshot(Some(&sessions));
        self.emit_event(DaemonEvent::AskingChanged { sessions });
    }

    /// Sets who judges before Auto-Ask (#468).
    pub fn set_judge(&self, settings: crate::judge::JudgeSettings) {
        self.emit_event(DaemonEvent::JudgeChanged { settings });
    }

    /// Broadcasts that an Auto-Ask nudge fired for `id` so attached GUIs can
    /// render the inline notice strip.
    pub fn notify_auto_nudge_fired(&self, id: SessionId, reason: String, debounce_ms: u64) {
        self.emit_event(DaemonEvent::AutoNudgeFired {
            id,
            reason: reason.clone(),
            debounce_ms,
        });
        let subs: Vec<Arc<Subscriber>> = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for sub in subs {
            let mut pending = sub.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if !pending.closed {
                pending.auto_nudges.push((id, reason.clone(), debounce_ms));
                sub.cv.notify_all();
            }
        }
    }

    /// Cleanly terminates all owned session process groups (concurrently,
    /// waiting for reaping so zero orphans/zombies remain), stops `RushBridge`,
    /// and notifies all subscribers & listeners.
    ///
    /// The connection threads, the signal thread and the accept loop call
    /// this. Each call returns only after all sessions are reaped, because
    /// the process ends when the accept loop returns.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(sched) = self
            .loop_scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            sched.signal_stop();
        }
        {
            // Under the lock, so that nobody falls asleep after this wake.
            let (lock, began) = &self.stop_began;
            let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            began.notify_all();
        }
        for end in std::mem::take(&mut *self.accept_loops()) {
            // It fails only when that loop is gone.
            let _ = (&end).write_all(&[1]);
        }
        // A caller that panicked leaves the rest to the next one.
        let mut announced = self.stopping.lock().unwrap_or_else(PoisonError::into_inner);
        self.hive.shutdown();
        drop(self.opening.write().unwrap_or_else(PoisonError::into_inner));
        let drained: Vec<Arc<ManagedSession>> = {
            let mut map = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *map).into_values().collect()
        };
        // Signal all sessions first so stubborn ones share one hangup grace window.
        for session in &drained {
            session.transport.terminate_within(STOP_GRACE);
        }
        for session in &drained {
            session.transport.wait();
        }
        let closing =
            std::mem::take(&mut *self.closing.lock().unwrap_or_else(PoisonError::into_inner));
        for thread in closing {
            let _ = thread.join();
        }
        let _ = self
            .rush
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        {
            let subs = self
                .subscribers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for sub in subs.iter() {
                sub.signal_shutdown();
            }
        }
        self.bump_status_notifier();
        let announce = !std::mem::replace(&mut *announced, true);
        // A listener may call `shutdown` again.
        drop(announced);
        if announce {
            self.emit_event(DaemonEvent::ShuttingDown);
        }
    }

    fn accept_loops(&self) -> MutexGuard<'_, Vec<UnixStream>> {
        self.accepting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Something can be read here as soon as a stop has begun. A stop that began
    /// before this call is seen only with [`DaemonState::is_shutting_down`].
    fn stop_signal(&self) -> io::Result<UnixStream> {
        let (here, there) = UnixStream::pair()?;
        self.accept_loops().push(here);
        Ok(there)
    }

    #[cfg(test)]
    pub(crate) fn has_subscriber(&self) -> bool {
        let subscribers = self.subscribers.lock();
        !subscribers
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    fn remove_subscriber(&self, gone: &Arc<Subscriber>) {
        let no_trusted_subscribers = {
            let mut subs = self
                .subscribers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            subs.retain(|sub| !Arc::ptr_eq(sub, gone));
            gone.trusted_window && !subs.iter().any(|sub| sub.trusted_window)
        };
        if no_trusted_subscribers {
            // Last trusted window subscriber disconnected: fail closed until a
            // fresh authoritative AskingChanged snapshot arrives, even if
            // unverified raw wire spectators remain connected.
            self.apply_asking_snapshot(None);
        }
    }

    #[cfg(test)]
    fn register_subscriber(&self) -> Arc<Subscriber> {
        self.register_subscriber_with_trust(true)
    }

    fn register_wire_subscriber(&self) -> Arc<Subscriber> {
        self.register_subscriber_with_trust(false)
    }

    fn register_subscriber_with_trust(&self, trusted_window: bool) -> Arc<Subscriber> {
        let sub = Subscriber::new(trusted_window);
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&sub));
        sub
    }
}

/// Calls `overdue` when this process is still there `limit` after a stop of
/// `state` has begun. A stop that finishes ends the process, and this thread
/// with it.
pub fn watch_stop(
    state: &Arc<DaemonState>,
    limit: Duration,
    overdue: impl FnOnce() + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    let state = Arc::clone(state);
    thread::Builder::new()
        .name("rustermd-stop-limit".into())
        .spawn(move || {
            state.wait_until_stopping();
            thread::sleep(limit);
            overdue();
        })
}

/// Running `rustermd` Unix domain socket server.
pub struct DaemonServer {
    socket_path: PathBuf,
    state: Arc<DaemonState>,
    accept_thread: Option<JoinHandle<()>>,
}

impl DaemonServer {
    /// Starts `rustermd` listening on `socket_path` with `0600` permissions.
    pub fn start(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        Self::start_with_state(socket_path, Arc::new(DaemonState::new()))
    }

    /// Starts `rustermd` using a caller-constructed [`Arc<DaemonState>`] so
    /// additional subsystems (e.g. Control Plane `#34`, auto-nudge `#36`) can
    /// share the same daemon state.
    pub fn start_with_state(
        socket_path: impl AsRef<Path>,
        state: Arc<DaemonState>,
    ) -> io::Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // What is left there is replaced when nothing answers, but only a file
        // of this user. A link or a file of another account stays.
        match fs::symlink_metadata(&socket_path) {
            Ok(found)
                if found.uid() != crate::peer::own_uid() || found.file_type().is_symlink() =>
            {
                return Err(
                    crate::peer::check_path(&socket_path, crate::peer::own_uid())
                        .err()
                        .unwrap_or_else(|| io::ErrorKind::PermissionDenied.into()),
                );
            }
            Ok(_) => {
                if UnixStream::connect(&socket_path).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("{DAEMON} is already running at {}", socket_path.display()),
                    ));
                }
                let _ = fs::remove_file(&socket_path);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let stop = state.stop_signal()?;
        let listener = UnixListener::bind(&socket_path)?;
        let bound = file_at(&socket_path);
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let _ = state.hive_socket.set(socket_path.clone());
        if crate::hive::enabled() {
            if let Err(e) = state.hive.recover(&socket_path) {
                eprintln!("{DAEMON}: Hive recovery unavailable: {e}");
            }
        }

        let server_state = Arc::clone(&state);
        let server_path = socket_path.clone();
        let accept_thread = thread::Builder::new()
            .name("rustermd-accept".into())
            .spawn(move || {
                accept_loop(listener, stop, server_state, &server_path);
                // Another `rustermd` may have the path by now.
                if file_at(&server_path) == bound {
                    let _ = fs::remove_file(&server_path);
                }
            })?;

        Ok(Self {
            socket_path,
            state,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn state(&self) -> &Arc<DaemonState> {
        &self.state
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Requests a clean shutdown of the daemon, which ends the accept loop.
    pub fn shutdown(&self) {
        self.state.shutdown();
    }

    /// Blocks until the daemon accept loop exits, all sessions are reaped, and
    /// the socket file has been unlinked.
    pub fn join(mut self) {
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DaemonServer {
    fn drop(&mut self) {
        if let Some(handle) = self.accept_thread.take() {
            self.state.shutdown();
            let _ = handle.join();
        }
    }
}

/// Which file is at this path. A new one with the same name is another one.
fn file_at(path: &Path) -> Option<(u64, u64)> {
    let found = fs::symlink_metadata(path).ok()?;
    Some((found.dev(), found.ino()))
}

/// Where the connections come from. The tests put a stand-in here that counts how
/// often [`accept_loop`] looks.
trait Door: AsRawFd + Sized {
    fn take(&self) -> io::Result<UnixStream>;

    fn wait(&self, stop: &UnixStream) -> io::Result<()> {
        wait_for_someone(self, stop)
    }
}

impl Door for UnixListener {
    fn take(&self) -> io::Result<UnixStream> {
        self.accept().map(|(stream, _)| stream)
    }
}

/// Sleeps until somebody connects or something is there at `stop`.
fn wait_for_someone(door: &impl Door, stop: &UnixStream) -> io::Result<()> {
    let mut ends = [door.as_raw_fd(), stop.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: `ends` holds two entries, and both descriptors stay open.
    match unsafe { libc::poll(ends.as_mut_ptr(), 2, -1) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Serves each connection on a thread of its own until a stop begins, which it
/// hears at `stop`. `door` must not block. See `docs/window-and-rustermd.md`.
fn accept_loop(door: impl Door, stop: UnixStream, state: Arc<DaemonState>, socket_path: &Path) {
    while !state.is_shutting_down() {
        match door.wait(&stop) {
            Ok(()) => {}
            // A signal.
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            // No memory in the kernel, for example. It would say so again at once.
            Err(_) => {
                thread::sleep(ACCEPT_PAUSE);
                continue;
            }
        }
        match door.take() {
            Ok(stream) => {
                let _ = stream.set_nonblocking(false);
                if state.is_shutting_down() {
                    break;
                }
                // Only a program of this user gets to the tabs.
                let own = crate::peer::own_uid();
                if crate::peer::check_peer(&stream, socket_path, own).is_err() {
                    continue;
                }
                let conn_state = Arc::clone(&state);
                let _ = thread::Builder::new()
                    .name("rustermd-conn".into())
                    .spawn(move || {
                        handle_connection(stream, conn_state);
                    });
            }
            // It was the stop, and nobody has connected.
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            // It would be there again at once, and this thread would only turn.
            Err(_) => thread::sleep(ACCEPT_PAUSE),
        }
    }
    state.shutdown();
}

fn handle_connection(stream: UnixStream, state: Arc<DaemonState>) {
    let _ = stream.set_read_timeout(Some(RPC_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(RPC_IO_TIMEOUT));
    let conn_peer = peer_pid_of_stream(&stream)
        .and_then(|pid| proc_pid_start_us(pid).map(|born_us| PeerStamp { pid, born_us }));
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut writer = writer_stream;
    let mut line = String::new();
    let mut has_room = false;

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if state.is_shutting_down() {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: DaemonRequest = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(err) => {
                let _ = write_json_line(
                    &mut writer,
                    &DaemonResponse::Error {
                        message: format!("invalid request: {err}"),
                    },
                );
                continue;
            }
        };

        if matches!(req, DaemonRequest::Subscribe) {
            // Registered first, so that no change after the "ok" goes untold.
            // Only this thread writes, so no push can come before the "ok".
            // Raw wire subscriptions receive normal push events but do NOT
            // count as trusted Window sources for loop question-state gates.
            let subscriber = state.register_wire_subscriber();
            if write_json_line(&mut writer, &DaemonResponse::Ok).is_ok() {
                let stream = reader.into_inner();
                // Without a second handle nothing could end the read of the
                // thread that watches, and the connection would stay open.
                let other = stream.try_clone().ok();
                if other.is_some() {
                    watch_for_end(stream, Arc::clone(&subscriber));
                }
                run_subscriber_loop(writer, &state, &subscriber);
                if let Some(other) = other {
                    let _ = other.shutdown(Shutdown::Both);
                }
            }
            state.remove_subscriber(&subscriber);
            return;
        }

        // Not for a subscription: it is dropped when it does not read, and with
        // much room that would be noticed late.
        if !has_room {
            has_room = true;
            make_room(&writer);
        }
        let is_shutdown = matches!(req, DaemonRequest::Shutdown);
        let resp =
            dispatch_request_on_conn_with_peer(&state, req, &mut reader, &mut writer, conn_peer);
        if write_json_line(&mut writer, &resp).is_err() {
            break;
        }
        if is_shutdown {
            state.shutdown();
            return;
        }
    }
}

struct DeliveryAuth<'a> {
    session: &'a ManagedSession,
    met: Option<String>,
    initial_user_input_seq: u64,
    initial_job: Option<(u32, u64)>,
    reader: &'a mut BufReader<UnixStream>,
    writer: &'a mut UnixStream,
    decision: Option<bool>,
    post_auth_error: Option<DaemonResponse>,
}

/// Per-call `deliver::Tab` adapter for atomic `DaemonRequest::DeliverMessage`.
/// Tracks this adapter's own programmatic writes separately from
/// `user_input_seq` so `deliver::try_now` accurately detects real human keys
/// (including keys buffered while the delivery lock is held) as `TypedBehind`
/// without contaminating `user_input_seq` or `half_written`.
struct LockedDeliveryTab<'a> {
    to: &'a crate::transport::InProcessTransport,
    half_written: bool,
    delivery_writes: u64,
    auth: DeliveryAuth<'a>,
    #[cfg(test)]
    on_look: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    on_after_paste: Option<Box<dyn FnOnce() + Send>>,
}

fn verify_delivery_preconditions(auth: &mut DeliveryAuth<'_>) -> bool {
    if auth.session.transport.terminal().input_closed() {
        auth.post_auth_error = Some(DaemonResponse::Error {
            message: "terminal input is closed".into(),
        });
        return false;
    }
    if auth.session.transport.user_input_seq() != auth.initial_user_input_seq {
        auth.post_auth_error = Some(DaemonResponse::Delivery(DeliveryReply {
            sent: false,
            stashed: false,
            busy: false,
            draft: None,
            reason: Some("OtherInput".into()),
        }));
        return false;
    }
    if let Some((exp_job_id, exp_gen)) = auth.initial_job {
        let job_matches = auth
            .session
            .transport
            .terminal()
            .loop_status_snapshot(None)
            .is_some_and(|s| s.job_id == Some(exp_job_id) && s.job_generation == Some(exp_gen));
        if !job_matches {
            auth.post_auth_error = Some(DaemonResponse::Delivery(DeliveryReply {
                sent: false,
                stashed: false,
                busy: false,
                draft: None,
                reason: Some("UnknownJob".into()),
            }));
            return false;
        }
    }
    if !verify_delivery_met(auth.session, auth.met.as_deref()) {
        auth.post_auth_error = Some(DaemonResponse::Delivery(DeliveryReply {
            sent: false,
            stashed: false,
            busy: false,
            draft: None,
            reason: Some("Ended".into()),
        }));
        return false;
    }
    let (_, live_status) = auth.session.transport.program_status();
    if live_status
        .as_ref()
        .is_some_and(|s| s.app.is_some() && s.state == crate::terminal::State::Blocked)
    {
        auth.post_auth_error = Some(DaemonResponse::Delivery(DeliveryReply {
            sent: false,
            stashed: false,
            busy: false,
            draft: None,
            reason: Some("Question".into()),
        }));
        return false;
    }
    true
}

impl crate::deliver::Tab for LockedDeliveryTab<'_> {
    fn look(&mut self) -> io::Result<crate::transport::Now> {
        let screen = self.to.snapshot();
        let (exit, status) = self.to.program_status();
        let now = crate::transport::Now {
            screen,
            exit,
            status,
            typed: self
                .to
                .user_input_seq()
                .saturating_add(self.delivery_writes),
        };
        #[cfg(test)]
        if let Some(hook) = self.on_look.take() {
            hook();
        }
        Ok(now)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes == b"\r" && !verify_delivery_preconditions(&mut self.auth) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "delivery precondition changed before Enter",
            ));
        }
        self.to.write_delivery_bytes(bytes)?;
        if !bytes.is_empty() {
            self.delivery_writes = self.delivery_writes.saturating_add(1);
            self.auth
                .session
                .delivered_input_seq
                .fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(test)]
        if bytes.starts_with(b"\x1b[200~") {
            if let Some(hook) = self.on_after_paste.take() {
                hook();
            }
        }
        Ok(())
    }

    fn pause(&mut self, pause: Duration) -> io::Result<()> {
        thread::sleep(pause);
        Ok(())
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn half_written(&self) -> bool {
        self.half_written
    }

    fn at_prompt(&mut self) -> bool {
        self.to.prompt() == Prompt::Ready
    }

    fn to_bottom(&mut self) {
        self.to.scroll_to_bottom();
    }

    fn in_front(&mut self) -> Option<&'static crate::deliver::agent::Agent> {
        crate::deliver::agent::in_front(self.agents(), self.to.pid())
    }

    fn wrapped(&mut self) -> bool {
        crate::deliver::agent::wrapped(self.agents(), self.to.pid())
    }

    fn front_job(&mut self) -> Option<u32> {
        crate::deliver::agent::front_job(self.to.pid())
    }

    fn begin_write(&mut self, _call: &crate::control::Call) -> bool {
        let auth = &mut self.auth;
        if let Some(decided) = auth.decision {
            return decided;
        }
        // Re-verify human input seq, foreground job/generation, closed state,
        // and `met` BEFORE sending DeliveryReady so stale requests abort with
        // 0 writes and no unnecessary authorization prompt.
        if !verify_delivery_preconditions(auth) {
            auth.decision = Some(false);
            return false;
        }
        // Ask the client once on this exact dedicated connection at the first
        // irreversible write point (after all read-only checks, with no screen
        // lock held across socket I/O).
        if write_json_line(auth.writer, &DaemonResponse::DeliveryReady).is_err() {
            auth.decision = Some(false);
            return false;
        }
        let prev_timeout = auth.reader.get_ref().read_timeout().ok().flatten();
        let _ = auth
            .reader
            .get_ref()
            .set_read_timeout(Some(AUTH_DECISION_TIMEOUT));
        let mut line = String::new();
        let read_res = auth.reader.read_line(&mut line);
        let _ = auth.reader.get_ref().set_read_timeout(prev_timeout);
        let proceed = match read_res {
            Ok(0) | Err(_) => false,
            Ok(_) => matches!(
                serde_json::from_str::<DaemonRequest>(line.trim()),
                Ok(DaemonRequest::DeliveryDecision { proceed: true })
            ),
        };
        if !proceed {
            auth.decision = Some(false);
            return false;
        }
        // Immediately re-verify closed state, human input seq, foreground
        // job/generation, and `met` program identity after approval.
        if !verify_delivery_preconditions(auth) {
            auth.decision = Some(false);
            return false;
        }
        auth.decision = Some(true);
        true
    }
}

/// Bounded wait for the client's single-use [`DaemonRequest::DeliveryDecision`]
/// on a dedicated `DeliverMessage` connection.
const AUTH_DECISION_TIMEOUT: Duration = Duration::from_secs(2);

fn verify_delivery_met(session: &ManagedSession, expected_met: Option<&str>) -> bool {
    let Some(expected) = expected_met else {
        return true;
    };
    let live_app = session.transport.program_status().1.and_then(|s| s.app);
    live_app.as_deref() == Some(expected)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PeerStamp {
    pid: u32,
    born_us: u64,
}

#[cfg(test)]
fn dispatch_request_on_conn(
    state: &Arc<DaemonState>,
    req: DaemonRequest,
    reader: &mut BufReader<UnixStream>,
    writer: &mut UnixStream,
) -> DaemonResponse {
    dispatch_request_on_conn_with_peer(state, req, reader, writer, None)
}

fn dispatch_request_on_conn_with_peer(
    state: &Arc<DaemonState>,
    req: DaemonRequest,
    reader: &mut BufReader<UnixStream>,
    writer: &mut UnixStream,
    conn_peer: Option<PeerStamp>,
) -> DaemonResponse {
    if let DaemonRequest::DeliverMessage {
        id,
        text,
        paste,
        whom,
        met,
        require_auth,
        came_age_ms,
        expected_user_input_seq,
    } = req
    {
        if !require_auth {
            return DaemonResponse::Error {
                message: "DeliverMessage requires explicit authorization handshake".into(),
            };
        }
        return handle_authorized_delivery(
            state,
            id,
            text,
            paste,
            whom,
            met,
            came_age_ms,
            expected_user_input_seq,
            reader,
            writer,
        );
    }
    if let DaemonRequest::LoopList { tab_id } = req {
        return handle_loop_list(state, tab_id, writer, conn_peer);
    }
    if let DaemonRequest::SetAutoNudge {
        global,
        sessions,
        judge,
        asking,
    } = req
    {
        // Unverified raw wire callers may still configure Auto-Ask / judge and
        // emit AskingChanged for existing listeners, but must not clear or
        // overwrite loop `question_state` until formal Window authentication exists.
        state.emit_event(DaemonEvent::AskingChanged { sessions: asking });
        state.set_judge(judge);
        state.set_auto_nudge(global, sessions);
        return DaemonResponse::Ok;
    }
    dispatch_request(state, req)
}

#[cfg(target_os = "macos")]
fn peer_pid_of_stream(stream: &UnixStream) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `stream` is a live Unix domain socket and `pid`/`len` are valid stack pointers.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    if rc == 0 && len == std::mem::size_of::<libc::pid_t>() as libc::socklen_t && pid > 0 {
        u32::try_from(pid).ok()
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
fn peer_pid_of_stream(_stream: &UnixStream) -> Option<u32> {
    None
}

#[cfg(target_os = "macos")]
fn proc_pid_start_us(pid: u32) -> Option<u64> {
    let pid_i32 = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: `proc_bsdinfo` is a plain C struct safe to zero-initialize.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: queries only the single target PID into a correctly sized stack buffer.
    let got = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if got != size || info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(not(target_os = "macos"))]
fn proc_pid_start_us(_pid: u32) -> Option<u64> {
    None
}

fn verify_loop_caller(
    state: &DaemonState,
    stream: &UnixStream,
    conn_peer: Option<PeerStamp>,
) -> Option<crate::loops::CallerContext> {
    let expected = conn_peer?;
    let live_pid = peer_pid_of_stream(stream)?;
    let live_born_us = proc_pid_start_us(live_pid)?;
    if live_pid != expected.pid || live_born_us != expected.born_us {
        return None;
    }
    // Snapshot candidate trusted sessions and release `sessions` lock before checks.
    let candidates: Vec<Arc<ManagedSession>> = state
        .sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .filter(|s| {
            s.origin == SessionOrigin::TrustedDirect && s.transport.pid() == Some(expected.pid)
        })
        .cloned()
        .collect();
    let mut matches: Vec<Arc<ManagedSession>> = candidates
        .into_iter()
        .filter(|s| {
            s.child_born_us == Some(expected.born_us) && s.transport.program_status().0.is_none()
        })
        .collect();
    if matches.len() != 1 {
        return None;
    }
    let session = matches.pop()?;
    Some(crate::loops::CallerContext {
        channel: crate::instance_name().into(),
        profile: session.binding.profile_id.clone(),
        verified: true,
    })
}

fn handle_loop_list(
    state: &Arc<DaemonState>,
    tab_id: Option<String>,
    stream: &UnixStream,
    conn_peer: Option<PeerStamp>,
) -> DaemonResponse {
    let Some(caller) = verify_loop_caller(state, stream, conn_peer) else {
        return DaemonResponse::Error {
            message: LOOP_UNAUTHORIZED_MSG.into(),
        };
    };
    let sched = state
        .loop_scheduler
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(sched) = sched else {
        return DaemonResponse::Error {
            message: "loop scheduler is not running".into(),
        };
    };
    let reply: LoopReplySlot<Vec<crate::loops::LoopRecord>> =
        Arc::new((Mutex::new(None), Condvar::new()));
    if let Err(message) = sched.enqueue_command(LoopCommand::List {
        caller,
        tab_id,
        reply: Arc::clone(&reply),
    }) {
        return DaemonResponse::Error { message };
    }
    match wait_loop_reply(&reply, LOOP_CMD_TIMEOUT) {
        Ok(records) => DaemonResponse::LoopList { records },
        Err(message) => DaemonResponse::Error { message },
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_authorized_delivery(
    state: &Arc<DaemonState>,
    id: SessionId,
    text: String,
    paste: bool,
    whom: DeliveryFor,
    met: Option<String>,
    came_age_ms: Option<u64>,
    expected_user_input_seq: Option<u64>,
    reader: &mut BufReader<UnixStream>,
    writer: &mut UnixStream,
) -> DaemonResponse {
    let Some(session) = state.get_managed(id) else {
        return DaemonResponse::Error {
            message: format!("unknown session {id}"),
        };
    };
    let Some(_guard) = state.try_acquire_loop_delivery_lock(id) else {
        return DaemonResponse::Delivery(DeliveryReply {
            sent: false,
            stashed: false,
            busy: true,
            draft: None,
            reason: Some("delivery lock is busy".into()),
        });
    };
    if session.transport.terminal().input_closed() {
        return DaemonResponse::Error {
            message: "terminal input is closed".into(),
        };
    }
    if !verify_delivery_met(&session, met.as_deref()) {
        return DaemonResponse::Delivery(DeliveryReply {
            sent: false,
            stashed: false,
            busy: false,
            draft: None,
            reason: Some("Ended".into()),
        });
    }
    // Read pure-human `user_input_seq` exactly once under the delivery lock so
    // `live_wire_seq` and `initial_user_input_seq` come from the same snapshot
    // and no human key arriving in between can slip past the guard.
    let initial_user_input_seq = session.transport.user_input_seq();
    let live_wire_seq =
        initial_user_input_seq.saturating_add(session.delivered_input_seq.load(Ordering::Acquire));
    if let Some(expected_seq) = expected_user_input_seq {
        if live_wire_seq != expected_seq {
            return DaemonResponse::Delivery(DeliveryReply {
                sent: false,
                stashed: false,
                busy: false,
                draft: None,
                reason: Some("OtherInput".into()),
            });
        }
    }
    let initial_job = session
        .transport
        .terminal()
        .loop_status_snapshot(None)
        .and_then(|s| Some((s.job_id?, s.job_generation?)));
    let auth = DeliveryAuth {
        session: &session,
        met: met.clone(),
        initial_user_input_seq,
        initial_job,
        reader,
        writer,
        decision: None,
        post_auth_error: None,
    };
    run_locked_delivery(&session, text, paste, whom, met, came_age_ms, auth)
}

fn run_locked_delivery(
    session: &ManagedSession,
    text: String,
    paste: bool,
    whom: DeliveryFor,
    met: Option<String>,
    came_age_ms: Option<u64>,
    auth: DeliveryAuth<'_>,
) -> DaemonResponse {
    let deliver_for = match whom {
        DeliveryFor::Anyone => crate::deliver::For::Anyone,
        DeliveryFor::Claude => crate::deliver::For::Claude,
        DeliveryFor::ClaudeKeys { enter } => crate::deliver::For::ClaudeKeys { enter },
    };
    let message_met = crate::deliver::Met::default();
    if let Some(app) = met {
        let _ = message_met.set(app);
    }
    // Use real elapsed age from the window (never fake `now - 1s`, never
    // serialize local `Instant` or raw human keystrokes).
    let came = came_age_ms
        .and_then(|ms| Instant::now().checked_sub(Duration::from_millis(ms)))
        .unwrap_or_else(Instant::now);
    let message = crate::deliver::Message {
        text,
        paste,
        call: Default::default(),
        came,
        whom: deliver_for,
        met: message_met,
    };
    let mut tab = LockedDeliveryTab {
        to: session.transport.as_ref(),
        half_written: session.transport.user_half_written(),
        delivery_writes: 0,
        auth,
        #[cfg(test)]
        on_look: session
            .on_delivery_look_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(),
        #[cfg(test)]
        on_after_paste: session
            .on_after_delivery_paste_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(),
    };
    let answer = crate::deliver::try_now(&mut tab, &message);
    if let Some(err_resp) = tab.auth.post_auth_error {
        return err_resp;
    }
    let reply = match answer {
        crate::deliver::Answer::Sent(draft) => {
            let label = match draft {
                crate::deliver::Draft::None => "none",
                crate::deliver::Draft::Restored => "restored",
                crate::deliver::Draft::Stashed => "stashed",
                crate::deliver::Draft::Unknown => "unknown",
            };
            DeliveryReply {
                sent: true,
                stashed: false,
                busy: false,
                draft: Some(label.into()),
                reason: None,
            }
        }
        crate::deliver::Answer::Not { why, stashed } => DeliveryReply {
            sent: false,
            stashed,
            busy: false,
            draft: None,
            reason: Some(format!("{why:?}")),
        },
    };
    DaemonResponse::Delivery(reply)
}

/// Validates that a `WriteHumanCommandSteps` batch matches one of the two
/// allowed `Live::run_shown` shapes, fixed delays, `INPUT_LIMIT` bounds, and
/// canonical `input::paste` payload encoding before acquiring the delivery lock
/// or writing any bytes.
fn validate_human_command_steps(steps: &[(u64, String)]) -> Result<Vec<(u64, Vec<u8>)>, String> {
    if steps.len() != 1 && steps.len() != 3 {
        return Err("invalid human command step shape or delay".into());
    }
    let mut decoded = Vec::with_capacity(steps.len());
    let mut total = 0usize;
    let mut total_est = 0usize;
    for (pause_ms, bytes_b64) in steps {
        let raw = bytes_b64.as_bytes();
        // Fast pre-decode bound so oversized payloads fail immediately without
        // allocating a huge decode buffer.
        let max_encoded = crate::terminal::INPUT_LIMIT.div_ceil(3).saturating_mul(4);
        if raw.len() > max_encoded {
            return Err("human command exceeds input limit".into());
        }
        if !raw.is_empty() && raw.len().is_multiple_of(4) {
            let pad = raw.iter().rev().take(2).take_while(|&&b| b == b'=').count();
            let est = (raw.len() / 4).saturating_mul(3).saturating_sub(pad);
            total_est = total_est.saturating_add(est);
            if est > crate::terminal::INPUT_LIMIT || total_est > crate::terminal::INPUT_LIMIT {
                return Err("human command exceeds input limit".into());
            }
        }
        let bytes = BASE64
            .decode(raw)
            .map_err(|err| format!("invalid base64 payload: {err}"))?;
        if bytes.is_empty() {
            return Err("human command step must not be empty".into());
        }
        total = total.saturating_add(bytes.len());
        if bytes.len() > crate::terminal::INPUT_LIMIT || total > crate::terminal::INPUT_LIMIT {
            return Err("human command exceeds input limit".into());
        }
        decoded.push((*pause_ms, bytes));
    }
    match decoded.as_slice() {
        // Claude Code: '!' (0ms) -> paste (35ms) -> CR (20ms).
        [(0, bang), (35, paste), (20, cr)]
            if bang == b"!" && cr == b"\r" && is_valid_command_paste(paste) =>
        {
            Ok(decoded)
        }
        // Other programs: single batch ending with CR (0ms).
        [(0, bytes)]
            if bytes
                .strip_suffix(b"\r")
                .is_some_and(is_valid_command_paste) =>
        {
            Ok(decoded)
        }
        _ => Err("invalid human command step shape or delay".into()),
    }
}

/// Checks that a command paste payload matches the canonical output shape of
/// `crate::input::paste` (non-empty valid UTF-8, `\n` normalized to `\r`, and
/// when bracketed: matched `\x1b[200~...\x1b[201~` wrapper with `\x1b`/`\x03`
/// stripped and no orphaned close marker).
fn is_valid_command_paste(bytes: &[u8]) -> bool {
    const OPEN: &[u8] = b"\x1b[200~";
    const CLOSE: &[u8] = b"\x1b[201~";

    if let Some(inner) = bytes.strip_prefix(OPEN) {
        let Some(inner) = inner.strip_suffix(CLOSE) else {
            return false;
        };
        let Ok(text) = std::str::from_utf8(inner) else {
            return false;
        };
        return !text.trim().is_empty()
            && !text.contains('\n')
            && !text.contains('\x1b')
            && !text.contains('\x03');
    }
    if bytes.windows(CLOSE.len()).any(|w| w == CLOSE) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    !text.trim().is_empty() && !text.contains('\n')
}

fn dispatch_request(state: &Arc<DaemonState>, req: DaemonRequest) -> DaemonResponse {
    match req {
        DaemonRequest::Pipeline {
            request,
            caller,
            binding,
        } => {
            if !crate::hive::enabled() {
                // Removing a profile asks this first. Nothing can be running.
                return match *request {
                    crate::hive::Request::CheckIdle { .. } => DaemonResponse::Pipeline {
                        value: serde_json::json!(true),
                    },
                    _ => DaemonResponse::Error {
                        message: crate::hive::DISABLED.into(),
                    },
                };
            }
            let binding = if let Some(id) = caller {
                let Some(info) = state.get_session_info(id) else {
                    return DaemonResponse::Error {
                        message: "Unknown pipeline caller".into(),
                    };
                };
                if binding.is_some_and(|b| b != info.binding) {
                    return DaemonResponse::Error {
                        message: "Pipeline caller binding changed".into(),
                    };
                }
                info.binding
            } else {
                binding
                    .or_else(|| {
                        state
                            .layout()
                            .and_then(|l| l.snapshot)
                            .and_then(|v| {
                                serde_json::from_value::<crate::profiles::Profile>(
                                    v.get("profile")?.clone(),
                                )
                                .ok()
                            })
                            .map(|p| p.binding())
                    })
                    .unwrap_or_default()
            };
            if !binding.valid() {
                return DaemonResponse::Error {
                    message: "Invalid pipeline profile".into(),
                };
            }
            if !state.is_shutting_down() {
                if let Some(socket) = state.hive_socket.get() {
                    return match state.hive.request(socket, *request, binding) {
                        Ok(value) => DaemonResponse::Pipeline { value },
                        Err(message) => DaemonResponse::Error { message },
                    };
                }
            }
            DaemonResponse::Error {
                message: "Hive is offline".into(),
            }
        }
        DaemonRequest::Hello { client_protocol } => {
            if client_protocol != DAEMON_PROTOCOL_VERSION {
                return DaemonResponse::Error {
                    message: format!(
                        "protocol version mismatch: client={client_protocol}, daemon={DAEMON_PROTOCOL_VERSION}"
                    ),
                };
            }
            DaemonResponse::Hello(state.hello_info())
        }
        DaemonRequest::Status => DaemonResponse::Status(state.status()),
        DaemonRequest::StartedBy { asked } => DaemonResponse::StartedBy {
            id: state.started_by(&asked),
        },
        DaemonRequest::SaveLayout { layout } => {
            state.save_layout(layout);
            DaemonResponse::Ok
        }
        DaemonRequest::SpawnSession { request } => {
            match state.spawn_session_with_origin(request, SessionOrigin::UntrustedRawWire) {
                Ok(session) => DaemonResponse::SessionSpawned { session },
                Err(message) => DaemonResponse::Error { message },
            }
        }
        DaemonRequest::WriteUser { id, bytes_b64 } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let bytes = match BASE64.decode(bytes_b64.as_bytes()) {
                Ok(b) => b,
                Err(err) => {
                    return DaemonResponse::Error {
                        message: format!("invalid base64 payload: {err}"),
                    };
                }
            };
            // Hold `loop_delivery_held` across lock check, leftover flush, and
            // `write_user` so no loop delivery can ever interleave between
            // checking `*held == false` and placing the key into the PTY FIFO.
            let _held = session
                .loop_delivery_held
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if *_held {
                if bytes.is_empty() {
                    return DaemonResponse::Ok;
                }
                if session.transport.terminal().input_closed() {
                    return DaemonResponse::Error {
                        message: "terminal input is closed".into(),
                    };
                }
                let mut q = session
                    .buffered_human_keys
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let used: usize = q.iter().map(Vec::len).sum();
                if used.saturating_add(bytes.len()) > MAX_BUFFERED_HUMAN_KEYS {
                    return DaemonResponse::Error {
                        message: "buffered human key queue is full".into(),
                    };
                }
                q.push_back(bytes);
                drop(q);
                session.transport.record_buffered_user_input_seq();
                return DaemonResponse::Ok;
            }
            // If an extreme full-reserve WouldBlock left un-replayed batches,
            // flush them in exact order first. On error, NEVER retain or count
            // the new `bytes` while returning `DaemonResponse::Error`.
            loop {
                let next_batch = session
                    .buffered_human_keys
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pop_front();
                let Some(batch) = next_batch else {
                    break;
                };
                match session.transport.write_buffered_user_replay(&batch) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        session
                            .buffered_human_keys
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push_front(batch);
                        return DaemonResponse::Error {
                            message: "terminal input queue temporarily full; retry later".into(),
                        };
                    }
                    Err(err) => {
                        session
                            .buffered_human_keys
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clear();
                        return DaemonResponse::Error {
                            message: err.to_string(),
                        };
                    }
                }
            }
            #[cfg(test)]
            {
                let hook = session
                    .before_unheld_write_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            match session.transport.write_user(&bytes) {
                Ok(()) => {
                    drop(_held);
                    state.maybe_notify_loop_input_clear(id);
                    DaemonResponse::Ok
                }
                Err(err) => DaemonResponse::Error {
                    message: err.to_string(),
                },
            }
        }
        DaemonRequest::WriteCheckedSteps { id, steps } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let Some(_guard) = state.try_acquire_loop_delivery_lock(id) else {
                return DaemonResponse::Error {
                    message: format!("session {id} delivery lock is busy"),
                };
            };
            if session.transport.terminal().input_closed() {
                return DaemonResponse::Error {
                    message: "terminal input is closed".into(),
                };
            }
            for (pause_ms, bytes_b64) in steps {
                let bytes = match BASE64.decode(bytes_b64.as_bytes()) {
                    Ok(b) => b,
                    Err(err) => {
                        return DaemonResponse::Error {
                            message: format!("invalid base64 payload: {err}"),
                        };
                    }
                };
                if pause_ms > 0 {
                    thread::sleep(Duration::from_millis(pause_ms));
                }
                if let Err(err) = session.transport.write_delivery_bytes(&bytes) {
                    return DaemonResponse::Error {
                        message: err.to_string(),
                    };
                }
                if !bytes.is_empty() {
                    session.delivered_input_seq.fetch_add(1, Ordering::AcqRel);
                }
            }
            DaemonResponse::Ok
        }
        DaemonRequest::WriteHumanCommandSteps { id, steps } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let decoded = match validate_human_command_steps(&steps) {
                Ok(decoded) => decoded,
                Err(message) => {
                    return DaemonResponse::Error { message };
                }
            };
            let Some(_guard) = state.try_acquire_loop_delivery_lock(id) else {
                return DaemonResponse::Error {
                    message: format!("session {id} delivery lock is busy"),
                };
            };
            if session.transport.terminal().input_closed() {
                return DaemonResponse::Error {
                    message: "terminal input is closed".into(),
                };
            }
            for (attempted, (pause_ms, bytes)) in decoded.into_iter().enumerate() {
                if pause_ms > 0 {
                    thread::sleep(Duration::from_millis(pause_ms));
                }
                if let Err(err) = session.transport.write_user(&bytes) {
                    let message = err.to_string();
                    return if attempted == 0 {
                        DaemonResponse::Error { message }
                    } else {
                        DaemonResponse::HumanCommandPartialError { message }
                    };
                }
            }
            DaemonResponse::Ok
        }
        DaemonRequest::DeliverMessage { .. } => DaemonResponse::Error {
            message: "DeliverMessage requires explicit authorization handshake".into(),
        },
        DaemonRequest::DeliveryDecision { .. } => DaemonResponse::Error {
            message: "unexpected DeliveryDecision without active DeliverMessage".into(),
        },
        DaemonRequest::SendControlInput { id, text, submit } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let Some(_guard) = state.try_acquire_loop_delivery_lock(id) else {
                return DaemonResponse::Error {
                    message: format!("session {id} delivery lock is busy"),
                };
            };
            let res = if submit && !text.is_empty() {
                // Keep the per-tab lock held across the delayed Enter byte so
                // no loop delivery can interleave with the trailing `\r`.
                session
                    .transport
                    .send_control_input(&text, false)
                    .and_then(|()| {
                        thread::sleep(transport::CONTROL_SUBMIT_DELAY);
                        session.transport.send_control_input("", true)
                    })
            } else {
                session.transport.send_control_input(&text, submit)
            };
            match res {
                Ok(()) => DaemonResponse::Ok,
                Err(err) => DaemonResponse::Error {
                    message: err.to_string(),
                },
            }
        }
        DaemonRequest::Resize {
            id,
            cols,
            rows,
            cell_w,
            cell_h,
        } => match state.resize_session(id, cols, rows, cell_w, cell_h) {
            Ok(changed) => DaemonResponse::Resize { changed },
            Err(err) => DaemonResponse::Error {
                message: err.to_string(),
            },
        },
        DaemonRequest::Scroll { id, delta_lines } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            session.transport.scroll(delta_lines);
            DaemonResponse::Ok
        }
        DaemonRequest::ScrollToBottom { id } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            session.transport.scroll_to_bottom();
            DaemonResponse::Ok
        }
        DaemonRequest::Snapshot { id, forms } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let screen = session.transport.snapshot();
            if forms.iter().any(|form| form == runs_form::RUNS) {
                DaemonResponse::Runs(RunsScreen::of(&screen))
            } else {
                let snapshot = (*screen).clone();
                DaemonResponse::Snapshot { snapshot }
            }
        }
        DaemonRequest::TailLines { id, max_lines } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let lines = session.transport.tail_lines(max_lines);
            DaemonResponse::TailLines { lines }
        }
        DaemonRequest::TextBetween { id, start, end } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let text = session.transport.text_between(start, end);
            DaemonResponse::Text { text }
        }
        DaemonRequest::ProgramStatus { id } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            DaemonResponse::ProgramStatus(session.status_reply())
        }
        DaemonRequest::Search { id, query } => match state.get_managed(id) {
            Some(session) => DaemonResponse::Matches {
                matches: session.transport.terminal().search(&query),
            },
            None => DaemonResponse::Error {
                message: format!("unknown session {id}"),
            },
        },
        DaemonRequest::ScrollToMatch { id, query, found } => match state.get_managed(id) {
            Some(session) => DaemonResponse::Found {
                found: session.transport.scroll_to_match(&query, found),
            },
            None => DaemonResponse::Error {
                message: format!("unknown session {id}"),
            },
        },
        DaemonRequest::ClearScrollback { id } => match state.get_managed(id) {
            Some(session) => {
                session.transport.clear_scrollback();
                DaemonResponse::Ok
            }
            None => DaemonResponse::Error {
                message: format!("unknown session {id}"),
            },
        },
        DaemonRequest::AcknowledgeStatus { id } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            session.transport.acknowledge_status();
            DaemonResponse::Ok
        }
        DaemonRequest::CloseSession { id } => {
            state.close_session(id);
            DaemonResponse::Ok
        }
        DaemonRequest::PromptState { id } => match state.get_managed(id) {
            Some(session) => DaemonResponse::Prompt {
                prompt: session.transport.prompt(),
            },
            None => DaemonResponse::Error {
                message: format!("unknown session {id}"),
            },
        },
        DaemonRequest::TypeAtPrompt { id, line } => {
            let Some(session) = state.get_managed(id) else {
                return DaemonResponse::Error {
                    message: format!("unknown session {id}"),
                };
            };
            let Some(_guard) = state.try_acquire_loop_delivery_lock(id) else {
                return DaemonResponse::Error {
                    message: format!("session {id} delivery lock is busy"),
                };
            };
            match session.transport.type_at_prompt(&line) {
                Ok(prompt) => DaemonResponse::Prompt { prompt },
                Err(err) => DaemonResponse::Error {
                    message: err.to_string(),
                },
            }
        }
        DaemonRequest::TelemetrySnapshot => DaemonResponse::Telemetry {
            snapshot: state.telemetry_snapshot(),
        },
        DaemonRequest::TelemetrySetOpen { open } => {
            state.set_telemetry_open(open);
            DaemonResponse::Ok
        }
        DaemonRequest::TelemetrySetGate { limit } => {
            state.set_gate(limit);
            DaemonResponse::Ok
        }
        DaemonRequest::TelemetrySetDebug {
            session_id,
            enabled,
        } => {
            state.set_debug(&session_id, enabled);
            DaemonResponse::Ok
        }
        DaemonRequest::TelemetryReset => {
            state.reset_stats();
            DaemonResponse::Ok
        }
        DaemonRequest::SetAutoNudge {
            global,
            sessions,
            judge,
            asking,
        } => {
            state.set_asking(asking);
            state.set_judge(judge);
            state.set_auto_nudge(global, sessions);
            DaemonResponse::Ok
        }
        DaemonRequest::LoopList { .. } => DaemonResponse::Error {
            message: LOOP_UNAUTHORIZED_MSG.into(),
        },
        DaemonRequest::Subscribe => DaemonResponse::Ok,
        DaemonRequest::Shutdown => DaemonResponse::ShutdownAck,
    }
}

/// Closes `subscriber` when its window has gone, also when there is nothing to
/// push. A window sends nothing after its request, so the read returns only at
/// the end of the connection. A window that sleeps with the Mac keeps its end.
/// Without a thread it is noticed at the next push.
fn watch_for_end(mut stream: UnixStream, subscriber: Arc<Subscriber>) {
    let _ = stream.set_read_timeout(None);
    let _ = thread::Builder::new()
        .name("rustermd-sub-end".into())
        .spawn(move || {
            let mut unread = [0; 64];
            loop {
                match stream.read(&mut unread) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
            subscriber.close();
        });
}

fn run_subscriber_loop(mut writer: UnixStream, state: &DaemonState, sub: &Subscriber) {
    let _ = writer.set_write_timeout(Some(SUBSCRIBER_WRITE_TIMEOUT));

    // Send latest telemetry immediately if already available.
    if let Some(snap) = state.telemetry_snapshot() {
        if write_json_line(
            &mut writer,
            &DaemonPush::Telemetry {
                snapshot: Box::new(snap),
            },
        )
        .is_err()
        {
            sub.close();
            return;
        }
    }

    loop {
        let (dirty_sessions, telemetry, auto_nudges, shutdown) = {
            let mut pending = sub.pending.lock().unwrap_or_else(PoisonError::into_inner);
            while pending.dirty_sessions.is_empty()
                && pending.telemetry.is_none()
                && pending.auto_nudges.is_empty()
                && !pending.shutdown
                && !pending.closed
            {
                pending = sub.cv.wait(pending).unwrap_or_else(PoisonError::into_inner);
            }
            if pending.closed {
                return;
            }
            let sessions = std::mem::take(&mut pending.dirty_sessions);
            let telemetry = pending.telemetry.take();
            let auto_nudges = std::mem::take(&mut pending.auto_nudges);
            let shutdown = pending.shutdown;
            (sessions, telemetry, auto_nudges, shutdown)
        };

        for session_id in dirty_sessions {
            if write_json_line(&mut writer, &DaemonPush::Wake { session_id }).is_err() {
                sub.close();
                return;
            }
        }
        for (session_id, reason, debounce_ms) in auto_nudges {
            if write_json_line(
                &mut writer,
                &DaemonPush::AutoNudgeFired {
                    session_id,
                    reason,
                    debounce_ms,
                },
            )
            .is_err()
            {
                sub.close();
                return;
            }
        }
        if let Some(snapshot) = telemetry {
            if write_json_line(
                &mut writer,
                &DaemonPush::Telemetry {
                    snapshot: Box::new(snapshot),
                },
            )
            .is_err()
            {
                sub.close();
                return;
            }
        }
        if shutdown {
            let _ = write_json_line(&mut writer, &DaemonPush::Shutdown);
            sub.close();
            return;
        }
    }
}

/// Gives the answers on this connection [`ANSWER_ROOM`]. When macOS refuses it,
/// as when the other end is gone, they go in smaller pieces.
fn make_room(stream: &UnixStream) {
    let size: *const libc::c_int = &ANSWER_ROOM;
    // SAFETY: the descriptor is open for as long as `stream`, and `size` points
    // to a constant of the given length.
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            size.cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

fn write_json_line<T: Serialize>(writer: &mut UnixStream, value: &T) -> io::Result<()> {
    let mut payload =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    payload.push(b'\n');
    writer.write_all(&payload)?;
    writer.flush()
}

#[path = "daemon_runs.rs"]
pub(crate) mod runs_form;
use runs_form::RunsScreen;

#[cfg(test)]
#[path = "daemon_subscribe_tests.rs"]
mod subscribe_tests;

#[cfg(test)]
#[path = "daemon_accept_tests.rs"]
mod accept_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Alone;
    use std::io::BufRead;
    use std::sync::atomic::AtomicU64;

    fn tmp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/hg-dm-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn subscriber_loop_pushes_initial_and_live_telemetry_and_cleans_up_closed_peers() {
        let state = Arc::new(DaemonState::default());

        // Seed an initial telemetry snapshot so `run_subscriber_loop` sends it immediately.
        let snap1 = TelemetrySnapshot {
            m1_no_shell_pct: 91.5,
            gate_limit: 4,
            ..Default::default()
        };
        state.push_telemetry_to_subscribers(snap1.clone());
        assert_eq!(state.telemetry_snapshot().as_ref(), Some(&snap1));

        // Register a closed subscriber to verify `push_telemetry_to_subscribers` prunes it.
        let closed_sub = state.register_subscriber();
        closed_sub.close();

        // Start a live subscriber over a UnixStream pair.
        let (srv_stream, cli_stream) = UnixStream::pair().unwrap();
        cli_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let srv_handle = srv_stream.try_clone().unwrap();
        let state_bg = Arc::clone(&state);
        let sub_thread = thread::spawn(move || {
            let sub = state_bg.register_subscriber();
            run_subscriber_loop(srv_stream, &state_bg, &sub);
        });

        let mut reader = BufReader::new(cli_stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let initial: DaemonPush = serde_json::from_str(line.trim()).unwrap();
        assert!(
            matches!(initial, DaemonPush::Telemetry { ref snapshot } if snapshot.gate_limit == 4)
        );

        // Push a second live telemetry snapshot and verify the subscriber receives it.
        let snap2 = TelemetrySnapshot {
            m1_no_shell_pct: 97.0,
            gate_limit: 8,
            ..Default::default()
        };
        state.push_telemetry_to_subscribers(snap2);
        line.clear();
        reader.read_line(&mut line).unwrap();
        let live: DaemonPush = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(live, DaemonPush::Telemetry { ref snapshot } if snapshot.gate_limit == 8));

        // Shut down the server's write half directly (which guarantees EPIPE on
        // the next `write_json_line` on macOS even if a parallel test forked
        // between `socketpair()` and `FIOCLEX` and still holds `cli_stream` open),
        // then drop the client reader and trigger another push so write fails
        // and cleans up cleanly.
        let _ = srv_handle.shutdown(std::net::Shutdown::Write);
        drop(srv_handle);
        let _ = reader.get_ref().shutdown(std::net::Shutdown::Both);
        drop(reader);
        state.push_telemetry_to_subscribers(TelemetrySnapshot {
            gate_limit: 12,
            ..Default::default()
        });
        sub_thread.join().unwrap();

        // Initial telemetry write failure on an already-closed peer exits cleanly without panic.
        let (broken_srv, broken_cli) = UnixStream::pair().unwrap();
        let _ = broken_srv.shutdown(std::net::Shutdown::Write);
        let _ = broken_cli.shutdown(std::net::Shutdown::Both);
        drop(broken_cli);
        let sub = state.register_subscriber();
        run_subscriber_loop(broken_srv, &state, &sub);
    }

    #[test]
    fn dispatch_and_connection_handle_edge_cases_and_rush_bridge_controls() {
        let state = Arc::new(DaemonState::default());

        // Direct `dispatch_request` for `Subscribe` returns `Ok`.
        assert!(matches!(
            dispatch_request(&state, DaemonRequest::Subscribe),
            DaemonResponse::Ok
        ));

        // Attach an isolated RushBridge backed by a mock UDS server so
        // `set_telemetry_open`, `set_gate`, `set_debug`, and `reset_stats` execute live.
        let rush_dir = tmp_dir("rush");
        let sock_path = rush_dir.join("rpc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_mock = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_mock);
        let mock_srv = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let mut buf = String::new();
                        let mut r = BufReader::new(s.try_clone().unwrap());
                        let _ = r.read_line(&mut buf);
                        let _ = s.write_all(b"{\"m1_no_shell_pct\":95.0,\"gate_limit\":6}\n");
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let bridge = RushBridge::start(PathBuf::from("/bin/sh"), rush_dir.clone(), |_| {}).unwrap();
        *state.rush.lock().unwrap() = Some(bridge);
        state.set_telemetry_open(true);
        state.set_gate(6);
        state.set_debug("1", true);
        state.reset_stats();
        state.set_telemetry_open(false);
        *state.rush.lock().unwrap() = None;
        stop_mock.store(true, Ordering::Relaxed);
        let _ = mock_srv.join();
        let _ = fs::remove_dir_all(&rush_dir);

        // `handle_connection` skips blank lines, handles malformed JSON, and serves valid RPCs.
        let (srv_stream, mut cli_stream) = UnixStream::pair().unwrap();
        let state_bg = Arc::clone(&state);
        let conn_thread = thread::spawn(move || {
            handle_connection(srv_stream, state_bg);
        });
        cli_stream.write_all(b"\n   \n").unwrap();
        let status_req = serde_json::to_string(&DaemonRequest::Status).unwrap();
        writeln!(cli_stream, "{status_req}").unwrap();
        cli_stream.flush().unwrap();
        let mut reader = BufReader::new(cli_stream.try_clone().unwrap());
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).unwrap();
        let resp: DaemonResponse = serde_json::from_str(resp_line.trim()).unwrap();
        assert!(matches!(resp, DaemonResponse::Status(_)));
        let _ = cli_stream.shutdown(std::net::Shutdown::Both);
        drop(reader);
        drop(cli_stream);
        conn_thread.join().unwrap();

        // Shut down state and verify `SpawnSession` dispatch returns `DaemonResponse::Error`.
        state.shutdown();
        let req = SpawnSessionRequest::from_options(
            "ws".into(),
            SpawnOptions::new("/bin/sh", "/tmp").args(["-c", "echo hi"]),
            false,
        );
        assert!(matches!(
            dispatch_request(&state, DaemonRequest::SpawnSession { request: req }),
            DaemonResponse::Error { .. }
        ));
    }

    #[test]
    fn auto_nudge_push_and_state_error_paths() {
        let fake_dir = tmp_dir("fake-rush");
        let state = Arc::new(DaemonState {
            rush_dirs: Some(RushDirs::under(fake_dir.join("runtime"))),
            ..DaemonState::default()
        });

        // SetAutoNudge RPC dispatches cleanly and emits event.
        let saw_cfg = Arc::new(AtomicBool::new(false));
        let saw_cfg_bg = Arc::clone(&saw_cfg);
        state.add_event_listener(Arc::new(move |ev| {
            if matches!(ev, DaemonEvent::AutoNudgeConfigChanged { .. }) {
                saw_cfg_bg.store(true, Ordering::Relaxed);
            }
        }));
        assert!(matches!(
            dispatch_request(
                &state,
                DaemonRequest::SetAutoNudge {
                    judge: Default::default(),
                    asking: Vec::new(),
                    global: Some(true),
                    sessions: vec![(1, false)],
                }
            ),
            DaemonResponse::Ok
        ));
        assert!(saw_cfg.load(Ordering::Relaxed));

        // AutoNudgeFired push reaches live subscriber, then write failure exits cleanly.
        let (srv_stream, cli_stream) = UnixStream::pair().unwrap();
        cli_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let srv_handle = srv_stream.try_clone().unwrap();
        let state_bg = Arc::clone(&state);
        let sub_thread = thread::spawn(move || {
            let sub = state_bg.register_subscriber();
            run_subscriber_loop(srv_stream, &state_bg, &sub);
        });
        // Wait until subscriber is registered.
        for _ in 0..100 {
            if !state.subscribers.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        state.notify_auto_nudge_fired(42, "plain_text_question".into(), 1500);
        let mut reader = BufReader::new(cli_stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let push: DaemonPush = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(
            push,
            DaemonPush::AutoNudgeFired {
                session_id: 42,
                debounce_ms: 1500,
                ..
            }
        ));

        // Force write failure on AutoNudgeFired push to exercise error cleanup branch.
        let _ = srv_handle.shutdown(std::net::Shutdown::Write);
        drop(srv_handle);
        drop(reader);
        state.notify_auto_nudge_fired(42, "closed".into(), 100);
        sub_thread.join().unwrap();

        // Unknown session error branches in resize_session & dispatch_request.
        assert!(state.resize_session(9999, 80, 24, 8, 16).is_err());
        assert!(matches!(
            dispatch_request(
                &state,
                DaemonRequest::Resize {
                    id: 9999,
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 16,
                }
            ),
            DaemonResponse::Error { .. }
        ));
        assert!(matches!(
            dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: 9999,
                    bytes_b64: String::new(),
                }
            ),
            DaemonResponse::Error { .. }
        ));
        assert!(matches!(
            dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: 9999,
                    bytes_b64: "!!!not-base64!!!".into(),
                }
            ),
            DaemonResponse::Error { .. }
        ));

        // Closed subscriber ignores wake_session / push_telemetry without panicking.
        let closed = Subscriber::new(true);
        closed.close();
        closed.wake_session(1);
        closed.push_telemetry(TelemetrySnapshot::default());

        // Unknown-session error branches across remaining dispatch_request arms.
        for req in [
            DaemonRequest::SendControlInput {
                id: 9999,
                text: "hi".into(),
                submit: true,
            },
            DaemonRequest::Scroll {
                id: 9999,
                delta_lines: 1,
            },
            DaemonRequest::screen_of(9999),
            DaemonRequest::TailLines {
                id: 9999,
                max_lines: 5,
            },
            DaemonRequest::TextBetween {
                id: 9999,
                start: Position { line: 0, column: 0 },
                end: Position { line: 0, column: 1 },
            },
            DaemonRequest::ProgramStatus { id: 9999 },
            DaemonRequest::AcknowledgeStatus { id: 9999 },
        ] {
            assert!(matches!(
                dispatch_request(&state, req),
                DaemonResponse::Error { .. }
            ));
        }

        // Spawning a non-fallback `rush` program triggers `ensure_rush_bridge` + env injection.
        let fake_rush = fake_dir.join("rush");
        std::os::unix::fs::symlink("/bin/sh", &fake_rush).unwrap();
        let mut rush_opts = SpawnOptions::new(&fake_rush, "/tmp").args(["-c", "echo ok"]);
        rush_opts.alone();
        let spawned = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                rush_opts,
                false,
            ))
            .unwrap();
        rush_bridge::assert_test_shims(&fake_dir.join("runtime"), &fake_rush);
        state.close_session(spawned.id);
        state.shutdown();
        let _ = fs::remove_dir_all(&fake_dir);
    }

    /// (#422) rustermd tells the shell that the hook gives the text in it.
    #[test]
    fn a_shell_with_the_hook_in_its_plugin_is_marked() {
        let dir = tmp_dir("start-hook");
        let data = dir.join("Library/Application Support/rusterm");
        fs::create_dir_all(&data).unwrap();
        let plugin = crate::claude_tab::write_plugin(&data).unwrap();
        let mut state = DaemonState::new();
        state.rush_dirs = None;
        let state = Arc::new(state);
        let out = dir.join("seen");
        let line = format!(
            "printf '%s|%s|%s' \"$RUSTERM_START_HOOK\" \"$RUSTERM_SESSION_ID\" \
             \"${{RUSTERM_AGENT_BRIEF-unset}}\" > '{0}.tmp' && mv '{0}.tmp' '{0}'",
            out.display()
        );
        let mut options = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", line.as_str()])
            .env(crate::claude_tab::PLUGIN_DIRS, &plugin);
        options.alone();
        let spawned = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .unwrap();
        let limit = Instant::now() + Duration::from_secs(10);
        while !out.exists() && Instant::now() < limit {
            thread::sleep(Duration::from_millis(10));
        }
        let seen = fs::read_to_string(&out).unwrap_or_default();
        state.close_session(spawned.id);
        state.shutdown();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(seen, format!("{0}|{0}|", spawned.id));
    }

    #[test]
    fn shutdown_ends_a_session_that_is_being_opened() {
        let dir = tmp_dir("open-at-stop");
        let rush = dir.join("rush");
        std::os::unix::fs::symlink("/bin/sh", &rush).unwrap();
        let mut state = DaemonState::new();
        // No bridge: nothing outside the test folder is read or written.
        state.rush_dirs = None;
        let state = Arc::new(state);

        // Holds the spawn after it has seen that no stop was asked for.
        let held = state.rush.lock().unwrap_or_else(PoisonError::into_inner);
        let spawning = {
            let state = Arc::clone(&state);
            let mut options = SpawnOptions::new(&rush, "/").args(["-c", "sleep 30"]);
            options.alone();
            thread::spawn(move || {
                state.spawn_session(SpawnSessionRequest::from_options(
                    "ws".into(),
                    options,
                    false,
                ))
            })
        };
        while state.next_id.load(Ordering::Acquire) == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        let stopping = {
            let state = Arc::clone(&state);
            thread::spawn(move || state.shutdown())
        };
        thread::sleep(Duration::from_millis(200));
        drop(held);
        let _ = spawning.join().unwrap();
        stopping.join().unwrap();
        let left = state.sessions.lock().unwrap().len();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(left, 0, "a session outlived the stop");
    }

    #[test]
    fn a_stop_of_all_tabs_waits_ten_seconds_before_it_kills() {
        assert_eq!(STOP_GRACE, Duration::from_secs(10));
    }

    #[test]
    fn a_stop_that_does_not_finish_is_given_up_after_the_limit() {
        assert_eq!(STOP_LIMIT, Duration::from_secs(20));
        let limit = Duration::from_millis(200);
        let state = Arc::new(DaemonState::new());
        let (told, overdue) = std::sync::mpsc::channel();
        watch_stop(&state, limit, move || told.send(Instant::now()).unwrap()).unwrap();
        // Nothing happens while no stop is asked for.
        assert!(overdue.recv_timeout(limit * 2).is_err());
        // This one hangs: something holds what it waits for.
        let held = state.stopping.lock().unwrap();
        let asked = Instant::now();
        let stop = {
            let state = Arc::clone(&state);
            thread::spawn(move || state.shutdown())
        };
        let given_up = overdue.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(given_up - asked >= limit);
        drop(held);
        stop.join().unwrap();
    }

    #[test]
    fn the_time_limit_does_not_look_for_a_stop_again_and_again() {
        let state = Arc::new(DaemonState::new());
        let (told, overdue) = std::sync::mpsc::channel();
        watch_stop(&state, Duration::ZERO, move || told.send(()).unwrap()).unwrap();
        thread::sleep(Duration::from_millis(500));
        state.shutdown();
        overdue.recv_timeout(Duration::from_secs(5)).unwrap();
        // One before it sleeps, one when it is woken, and one that macOS may
        // add without a reason.
        let looks = state.stop_looks.load(Ordering::Relaxed);
        assert!(looks <= 3, "it looked {looks} times");
    }

    #[test]
    fn a_stop_that_began_before_the_time_limit_counts() {
        let state = Arc::new(DaemonState::new());
        state.shutdown();
        let (told, overdue) = std::sync::mpsc::channel();
        watch_stop(&state, Duration::ZERO, move || told.send(()).unwrap()).unwrap();
        overdue.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    fn spawn_cat_in_daemon() -> (Arc<DaemonState>, SessionInfo) {
        let state = Arc::new(DaemonState::new());
        let mut options = SpawnOptions::new("/bin/cat", "/tmp");
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn isolated /bin/cat in daemon");
        (state, info)
    }

    #[test]
    fn managed_session_loop_port_observes_source_question_states_fail_closed() {
        use crate::loops::{LoopTabPort, QuestionState};

        let (state, info) = spawn_cat_in_daemon();
        let port = state
            .loop_tab_port(info.id)
            .expect("loop_tab_port implemented");

        // Unrecorded question state must fail closed as Unverifiable.
        assert_eq!(port.observe().question, QuestionState::Unverifiable);

        for q in [
            QuestionState::OpenHere,
            QuestionState::RoutedToConsole,
            QuestionState::Folded,
            QuestionState::None,
        ] {
            state.set_loop_question_state(info.id, q);
            assert_eq!(
                port.observe().question,
                q,
                "question state {q:?} must be preserved without downgrading to None"
            );
        }
        state.shutdown();
    }

    #[test]
    fn managed_session_loop_port_blocks_half_written_and_whitespace_drafts() {
        use crate::loops::{BoxState, LoopTabPort};

        let (state, info) = spawn_cat_in_daemon();
        let port = state
            .loop_tab_port(info.id)
            .expect("loop_tab_port implemented");
        let transport = state.get_transport(info.id).expect("transport");

        transport.write_user(b"abc").expect("partial input");
        assert_ne!(
            port.observe().box_state,
            BoxState::Empty,
            "half-written input must block loop delivery"
        );

        transport.write_user(b"\r").expect("submit partial");
        transport.write_user(b"   ").expect("whitespace draft");
        assert_ne!(
            port.observe().box_state,
            BoxState::Empty,
            "whitespace-only draft must remain blocked and untouched"
        );
        state.shutdown();
    }

    fn spawn_bracketed_cat_in_daemon() -> (Arc<DaemonState>, SessionInfo) {
        let state = Arc::new(DaemonState::new());
        let mut options = SpawnOptions::new("/bin/sh", "/tmp")
            .args(["-c", "printf '\\033[?2004h'; exec /bin/cat"]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn isolated bracketed /bin/cat in daemon");
        let session = state.get_managed(info.id).expect("managed session");
        let notifier = state.status_notifier();
        let (lock, cv) = &*notifier;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !session.transport.terminal().bracketed_paste_enabled() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = (deadline - now).min(Duration::from_millis(20));
            let (next, _) = cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
        assert!(
            session.transport.terminal().bracketed_paste_enabled(),
            "test fixture must enable bracketed paste mode before positive paste test"
        );
        (state, info)
    }

    #[test]
    fn managed_port_bracketed_cat_without_box_or_live_identity_refuses_paste_and_leaves_lock_free()
    {
        use crate::loops::{BoxState, EnterConfirm, LoopTabPort, QuestionState};

        let (state, info) = spawn_bracketed_cat_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");

        // Phase 1: default Unverifiable question state must refuse paste_only.
        assert_eq!(port.observe().question, QuestionState::Unverifiable);
        assert!(
            port.paste_only("blocked while unverifiable").is_err(),
            "bracketed cat without asking snapshot must refuse paste_only"
        );
        assert_eq!(
            port.confirm_and_submit_enter(),
            (EnterConfirm::NotSent, 0),
            "refused paste must send 0 Enter"
        );
        assert!(
            state.try_acquire_loop_delivery_lock(info.id).is_some(),
            "refused paste must leave per-tab lock free"
        );

        // Phase 2: even with explicit empty asking snapshot, missing recognized
        // empty box, live job, and trusted conversation must still fail closed.
        state.apply_asking_snapshot(Some(&[]));
        let obs = port.observe();
        assert_eq!(obs.question, QuestionState::None);
        assert_ne!(obs.box_state, BoxState::Empty);
        assert!(obs.live_job.is_none());
        assert!(obs.conversation_id.is_none());
        assert!(
            port.paste_only("blocked without box or live identity")
                .is_err(),
            "bracketed cat without recognized box or live identity must still refuse paste_only"
        );
        assert_eq!(
            port.confirm_and_submit_enter(),
            (EnterConfirm::NotSent, 0),
            "refused paste must still send 0 Enter"
        );
        assert!(
            state.try_acquire_loop_delivery_lock(info.id).is_some(),
            "refused paste must leave per-tab lock free"
        );
        state.shutdown();
    }

    #[test]
    fn managed_session_loop_port_paste_and_enter_do_not_bump_user_seq() {
        use crate::loops::LoopTabPort;

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state
            .loop_tab_port(info.id)
            .expect("loop_tab_port implemented");
        let transport = state.get_transport(info.id).expect("transport");
        let seq_before = transport.user_input_seq();

        port.paste_only("hello daemon")
            .expect("paste_only succeeds");
        assert_eq!(transport.user_input_seq(), seq_before);

        let (_confirm, _seq) = port.confirm_and_submit_enter();
        assert_eq!(transport.user_input_seq(), seq_before);

        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_session_loop_port_rejects_multiline_paste_when_bracketed_paste_is_off() {
        use crate::loops::LoopTabPort;

        let (state, info) = spawn_cat_in_daemon();
        let port = state
            .loop_tab_port(info.id)
            .expect("loop_tab_port implemented");
        let session = state.get_managed(info.id).expect("managed session");
        assert!(
            !session.transport.terminal().bracketed_paste_enabled(),
            "fresh /bin/cat must start with bracketed paste disabled"
        );

        let res = port.paste_only("line-1\nline-2");
        assert!(
            res.is_err(),
            "paste_only must refuse multi-line text when bracketed paste mode is off"
        );
        state.shutdown();
    }

    #[test]
    fn daemon_asking_snapshot_syncs_open_clears_and_fails_closed_on_disconnect() {
        use crate::loops::{LoopTabPort, QuestionState};

        let (state, s1) = spawn_cat_in_daemon();
        let mut opts2 = SpawnOptions::new("/bin/cat", "/tmp");
        opts2.alone();
        let s2 = state
            .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts2, false))
            .expect("spawn s2");
        let p1 = state.loop_tab_port(s1.id).expect("p1");
        let p2 = state.loop_tab_port(s2.id).expect("p2");

        // Fresh unreceived state fails closed as Unverifiable.
        assert_eq!(p1.observe().question, QuestionState::Unverifiable);
        assert_eq!(p2.observe().question, QuestionState::Unverifiable);

        // Authoritative snapshot marks s1 as OpenHere and s2 as None.
        state.apply_asking_snapshot(Some(&[s1.id]));
        assert_eq!(p1.observe().question, QuestionState::OpenHere);
        assert_eq!(p2.observe().question, QuestionState::None);

        // Disconnected/missing snapshot MUST fail closed, never treated as empty list.
        state.apply_asking_snapshot(None);
        assert_eq!(p1.observe().question, QuestionState::Unverifiable);
        assert_eq!(p2.observe().question, QuestionState::Unverifiable);
        state.shutdown();
    }

    #[test]
    fn daemon_conversation_binding_must_match_trusted_id_not_session_number() {
        use crate::loops::LoopTabPort;

        let (state, s1) = spawn_cat_in_daemon();
        let mut opts2 = SpawnOptions::new("/bin/cat", "/tmp");
        opts2.alone();
        let s2 = state
            .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts2, false))
            .expect("spawn s2");
        let p1 = state.loop_tab_port(s1.id).expect("p1");
        let p2 = state.loop_tab_port(s2.id).expect("p2");

        assert_eq!(p1.observe().conversation_id, None);
        assert_eq!(p2.observe().conversation_id, None);

        // Cache alone without live producer evidence MUST stay None (fail-closed).
        state.set_loop_conversation_id(s1.id, Some("conv-cached-only".into()));
        assert_eq!(
            p1.observe().conversation_id,
            None,
            "cached conversation_id without live evidence must never be trusted"
        );
        assert_eq!(p2.observe().conversation_id, None);

        // Explicit synthetic live producer on s1 resolves conv-trusted-1; s2 stays None.
        state.set_loop_conversation_producer(
            s1.id,
            Some(Arc::new(|_job| Some("conv-trusted-1".to_owned()))),
        );
        assert_eq!(
            p1.observe().conversation_id.as_deref(),
            Some("conv-trusted-1")
        );
        assert_eq!(p2.observe().conversation_id, None);
        state.shutdown();
    }

    #[test]
    fn daemon_asking_mid_flight_blocks_enter_on_pre_enter_observe() {
        use crate::loops::{LoopTabPort, QuestionState};

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");

        // Establish a known clear baseline with the already-implemented setter
        // so initial Unverifiable cannot mask a no-op apply_asking_snapshot.
        state.set_loop_question_state(info.id, QuestionState::None);
        assert_eq!(port.observe().question, QuestionState::None);

        port.paste_only("hello").expect("paste ok");
        assert!(
            !port.pre_enter_observe("hello").new_prompt_or_menu_or_shell,
            "baseline with no question and no half-written input must not block"
        );

        // Raise a question via the system under test between paste and Enter.
        state.apply_asking_snapshot(Some(&[info.id]));
        assert_eq!(
            port.observe().question,
            QuestionState::OpenHere,
            "apply_asking_snapshot must mark the asking tab as OpenHere"
        );
        assert!(
            port.pre_enter_observe("hello").new_prompt_or_menu_or_shell,
            "question raised mid-flight must block Enter on pre_enter_observe"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn daemon_loop_delivery_lock_is_exclusive_per_tab() {
        let (state, s1) = spawn_cat_in_daemon();
        let mut opts2 = SpawnOptions::new("/bin/cat", "/tmp");
        opts2.alone();
        let s2 = state
            .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts2, false))
            .expect("spawn s2");

        let guard1 = state
            .try_acquire_loop_delivery_lock(s1.id)
            .expect("first lock acquisition on s1 succeeds");
        assert!(
            state.try_acquire_loop_delivery_lock(s1.id).is_none(),
            "second concurrent lock on same tab s1 must be rejected"
        );
        let guard2 = state
            .try_acquire_loop_delivery_lock(s2.id)
            .expect("different tab s2 lock must be unaffected");
        drop(guard1);
        drop(guard2);

        assert!(
            state.try_acquire_loop_delivery_lock(s1.id).is_some(),
            "lock on s1 must be re-acquirable after drop"
        );
        state.shutdown();
    }

    #[test]
    fn managed_session_loop_port_rejects_enter_without_holding_per_tab_lock() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        let (state, info) = spawn_cat_in_daemon();
        let port = state
            .loop_tab_port(info.id)
            .expect("loop_tab_port implemented");

        // Calling confirm_and_submit_enter without an active paste/lock must NOT send Enter.
        let (confirm, _seq) = port.confirm_and_submit_enter();
        assert_ne!(
            confirm,
            EnterConfirm::Confirmed,
            "must never confirm Enter when the per-tab delivery lock/paste is not held"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn daemon_set_auto_nudge_entry_syncs_asking_and_last_subscriber_disconnect_fails_closed() {
        use crate::loops::{LoopTabPort, QuestionState};

        let (state, s1) = spawn_cat_in_daemon();
        let mut opts2 = SpawnOptions::new("/bin/cat", "/tmp");
        opts2.alone();
        let s2 = state
            .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts2, false))
            .expect("spawn s2");
        let p1 = state.loop_tab_port(s1.id).expect("p1");
        let p2 = state.loop_tab_port(s2.id).expect("p2");

        let sub = state.register_subscriber();
        let resp = dispatch_request(
            &state,
            DaemonRequest::SetAutoNudge {
                global: None,
                sessions: Vec::new(),
                judge: Default::default(),
                asking: vec![s1.id],
            },
        );
        assert!(matches!(resp, DaemonResponse::Ok));
        assert_eq!(p1.observe().question, QuestionState::OpenHere);
        assert_eq!(p2.observe().question, QuestionState::None);

        // Last window subscriber disconnects -> fail closed as Unverifiable.
        state.remove_subscriber(&sub);
        assert_eq!(p1.observe().question, QuestionState::Unverifiable);
        assert_eq!(p2.observe().question, QuestionState::Unverifiable);
        state.shutdown();
    }

    #[test]
    fn daemon_send_control_input_and_type_at_prompt_respect_per_tab_loop_lock() {
        let (state, s1) = spawn_cat_in_daemon();
        let mut opts2 = SpawnOptions::new("/bin/cat", "/tmp");
        opts2.alone();
        let s2 = state
            .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts2, false))
            .expect("spawn s2");

        let _guard = state
            .try_acquire_loop_delivery_lock(s1.id)
            .expect("lock s1");

        let ctrl_resp = dispatch_request(
            &state,
            DaemonRequest::SendControlInput {
                id: s1.id,
                text: "clash".into(),
                submit: true,
            },
        );
        assert!(
            matches!(ctrl_resp, DaemonResponse::Error { .. }),
            "SendControlInput on locked tab s1 must be rejected without interleaving"
        );

        let prompt_resp = dispatch_request(
            &state,
            DaemonRequest::TypeAtPrompt {
                id: s1.id,
                line: "echo clash".into(),
            },
        );
        assert!(
            matches!(prompt_resp, DaemonResponse::Error { .. }),
            "TypeAtPrompt on locked tab s1 must be rejected without interleaving"
        );

        // Other tab s2 must remain usable while s1 is locked.
        let other_resp = dispatch_request(
            &state,
            DaemonRequest::SendControlInput {
                id: s2.id,
                text: "ok".into(),
                submit: false,
            },
        );
        assert!(matches!(other_resp, DaemonResponse::Ok));
        state.shutdown();
    }

    #[test]
    fn daemon_write_user_succeeds_without_losing_bytes_while_loop_lock_is_held() {
        let (state, s1) = spawn_cat_in_daemon();
        let transport = state.get_transport(s1.id).expect("transport");
        let seq_before = transport.user_input_seq();
        let guard = state
            .try_acquire_loop_delivery_lock(s1.id)
            .expect("lock s1");

        for chunk in [b"human-1".as_slice(), b"human-2".as_slice()] {
            let resp = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: s1.id,
                    bytes_b64: BASE64.encode(chunk),
                },
            );
            assert!(matches!(resp, DaemonResponse::Ok));
        }
        assert_eq!(transport.user_input_seq(), seq_before + 2);
        drop(guard);
        // Replaying buffered batches on unlock must NOT double-count user_input_seq.
        assert_eq!(transport.user_input_seq(), seq_before + 2);
        state.shutdown();
    }

    #[test]
    fn managed_loop_port_conversation_switch_same_pgid_blocks_enter_and_unknown_never_falls_back() {
        use crate::loops::LoopTabPort;

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");
        let active = Arc::new(Mutex::new(Some("conv-a".to_owned())));
        let active_cb = Arc::clone(&active);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                active_cb.lock().expect("lock").clone()
            })),
        );

        // Initial trusted conversation ID must come from the live producer.
        assert_eq!(
            port.observe().conversation_id.as_deref(),
            Some("conv-a"),
            "observe must read the live conversation producer"
        );

        port.paste_only("hello").expect("paste ok");

        // Same PGID & same generation, conversation switched to conv-b before Enter.
        *active.lock().expect("lock") = Some("conv-b".to_owned());
        assert_eq!(
            port.pre_enter_observe("hello").conversation_id.as_deref(),
            Some("conv-b"),
            "pre_enter_observe must reflect switched conversation ID (blocking Enter)"
        );

        // When producer becomes unknown (None), must NEVER fall back to cached conv-a/conv-b.
        *active.lock().expect("lock") = None;
        assert_eq!(
            port.observe().conversation_id,
            None,
            "unknown live conversation must fail closed without fallback"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_pre_enter_rejects_missing_or_mismatched_paste_echo() {
        use crate::loops::LoopTabPort;

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");
        port.paste_only("actual-paste-text").expect("paste ok");

        // Asking pre_enter_observe to verify text that was NOT echoed on screen
        // must return pasted_text_matches_verbatim == false (never hardcoded true).
        let pre = port.pre_enter_observe("completely-different-expected-text");
        assert!(
            !pre.pasted_text_matches_verbatim,
            "pre_enter_observe must verify actual screen/input-box echo, not hardcode true"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_enter_without_verified_submit_ack_returns_unknown_not_confirmed() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");
        port.paste_only("hello").expect("paste ok");

        // Plain /bin/cat provides no verifiable input-box submission receipt;
        // PTY write Ok(()) alone only means bytes were queued, never Confirmed.
        let (confirm, _seq) = port.confirm_and_submit_enter();
        assert_ne!(
            confirm,
            EnterConfirm::Confirmed,
            "queuing \\r into PTY must not be treated as EnterConfirm::Confirmed without verification"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_observe_without_readable_input_box_never_claims_empty() {
        use crate::loops::{BoxState, LoopTabPort};

        let (state, info) = spawn_cat_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");

        // Plain /bin/cat has no recognized Claude/Codex/agy input box;
        // observe() must NOT assume BoxState::Empty when !user_half_written.
        assert_ne!(
            port.observe().box_state,
            BoxState::Empty,
            "unrecognized or unreadable screen must not be reported as BoxState::Empty"
        );
        state.shutdown();
    }

    fn spawn_claude_box_in_daemon(
        prompt_line: &str,
        cursor_col: usize,
    ) -> (Arc<DaemonState>, SessionInfo) {
        let state = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        // Draws a real Claude Code box with 1 blank status row below it and
        // waits on /bin/cat so the screen stays deterministic.
        let script = format!(
            "printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n%s\\r\\n%s\\r\\nready\\033[2;%dH' '{edge}' '{prompt_line}' '{edge}' {cursor_col}; exec /bin/cat"
        );
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args(["-c", &script]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn synthetic claude box in daemon");
        let session = state.get_managed(info.id).expect("managed session");
        let notifier = state.status_notifier();
        let (lock, cv) = &*notifier;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !session.transport.terminal().bracketed_paste_enabled() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = (deadline - now).min(Duration::from_millis(20));
            let (next, _) = cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
        (state, info)
    }

    #[test]
    fn managed_port_detects_whitespace_draft_and_nonempty_box_without_clearing() {
        use crate::loops::{BoxState, LoopTabPort};

        // Whitespace-only draft: cursor at column 6 (after "❯   ").
        let (state_ws, info_ws) = spawn_claude_box_in_daemon("❯   ", 6);
        let port_ws = state_ws.loop_tab_port(info_ws.id).expect("port ws");
        assert!(
            matches!(port_ws.observe().box_state, BoxState::Draft(_)),
            "whitespace-only input inside a real box must be reported as BoxState::Draft"
        );
        state_ws.shutdown();

        // Non-empty draft: "❯ hello" with cursor at column 8.
        let (state_txt, info_txt) = spawn_claude_box_in_daemon("❯ hello", 8);
        let port_txt = state_txt.loop_tab_port(info_txt.id).expect("port txt");
        assert!(
            matches!(port_txt.observe().box_state, BoxState::Draft(ref s) if s == "hello"),
            "non-empty box must report BoxState::Draft(\"hello\")"
        );
        state_txt.shutdown();
    }

    #[test]
    fn managed_port_pre_enter_accepts_exact_verbatim_echo_and_rejects_mismatch() {
        use crate::loops::LoopTabPort;

        // Box displays "❯ hello loop" with cursor at column 13.
        let (state, info) = spawn_claude_box_in_daemon("❯ hello loop", 13);
        let port = state.loop_tab_port(info.id).expect("port");
        assert!(
            port.pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "exact verbatim text inside real box must pass pre_enter_observe"
        );
        assert!(
            !port
                .pre_enter_observe("hello DIFFERENT")
                .pasted_text_matches_verbatim,
            "mismatched text inside real box must fail pre_enter_observe"
        );
        state.shutdown();
    }

    fn box_state_kind(state: &crate::loops::BoxState) -> &'static str {
        use crate::loops::BoxState;
        match state {
            BoxState::Empty => "empty",
            BoxState::Draft(_) => "draft",
            BoxState::HalfLine => "half_line",
            BoxState::Menu => "menu",
            BoxState::ShellMode => "shell",
            BoxState::Unknown => "unknown",
        }
    }

    fn wait_for_responder_ready(
        state: &Arc<DaemonState>,
        info: &SessionInfo,
        expect_empty: bool,
    ) -> crate::loops::TabObservation {
        use crate::loops::{BoxState, LoopTabPort};

        let session = state.get_managed(info.id).expect("managed session");
        let port = state.loop_tab_port(info.id).expect("port");
        let notifier = state.status_notifier();
        let (lock, cv) = &*notifier;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let bp = session.transport.terminal().bracketed_paste_enabled();
            let obs = port.observe();
            let box_ready = if expect_empty {
                matches!(obs.box_state, BoxState::Empty)
            } else {
                matches!(obs.box_state, BoxState::Draft(ref s) if s == "hello loop")
            };
            if bp && obs.live_job.is_some() && obs.report_seq > 0 && box_ready {
                return obs;
            }
            let now = Instant::now();
            if now >= deadline {
                panic!(
                    "synthetic responder not ready within 2s: bp={bp}, has_live_job={}, report_seq={}, box_kind={}",
                    obs.live_job.is_some(),
                    obs.report_seq,
                    box_state_kind(&obs.box_state),
                );
            }
            let remaining = (deadline - now).min(Duration::from_millis(20));
            let (next, _) = cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
    }

    fn spawn_responder_claude_box_in_daemon(
        after_enter_printf: &str,
    ) -> (Arc<DaemonState>, SessionInfo) {
        let (state, info, _obs) = spawn_empty_claude_tui_with_after_enter(after_enter_printf);
        (state, info)
    }

    #[test]
    fn managed_port_enter_confirms_only_on_empty_box_and_new_root_working() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        let edge = "─".repeat(80);
        let after = format!(
            "'\\033]7501;state=working:app=claude-code\\007\\033[2J\\033[H{edge}\\r\\n❯ \\r\\n{edge}\\r\\nworking\\033[2;3H'"
        );
        let (state, info) = spawn_responder_claude_box_in_daemon(&after);
        state.apply_asking_snapshot(Some(&[]));
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        assert_eq!(before.question, crate::loops::QuestionState::None);
        assert!(before.live_job.is_some());
        let before_seq = before.report_seq;
        port.paste_only("hello loop").expect("paste ok");
        assert!(
            port.pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "fake TUI must echo pasted text before starting the 250ms Enter-confirm window"
        );

        let (confirm, seq) = port.confirm_and_submit_enter();
        let after_obs = port.observe();
        assert_eq!(
            after_obs.live_job, before.live_job,
            "responder must keep same foreground job and generation"
        );
        assert_eq!(
            confirm,
            EnterConfirm::Confirmed,
            "cleared box plus new root Working report must confirm Enter once (seq={seq}, before_seq={before_seq}, box_kind={})",
            box_state_kind(&after_obs.box_state),
        );
        assert!(seq > before_seq);
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_enter_ignores_unrelated_idle_report_while_text_remains_in_box() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        // Emits a new Idle report on Enter, while "hello loop" REMAINS in the box.
        let after = "'\\033]7501;state=idle:app=claude-code\\007'";
        let (state, info) = spawn_responder_claude_box_in_daemon(after);
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        assert!(before.live_job.is_some());
        port.paste_only("hello loop").expect("paste ok");

        let (confirm, _seq) = port.confirm_and_submit_enter();
        let after_obs = port.observe();
        assert_eq!(after_obs.live_job, before.live_job);
        assert!(
            after_obs.report_seq > before.report_seq,
            "fixture must actually read Enter and emit a newer Idle report"
        );
        assert_eq!(
            confirm,
            EnterConfirm::Unknown,
            "new Idle report while pasted text stays in box must return Unknown"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_enter_requires_new_root_working_not_just_cleared_box() {
        use crate::loops::{BoxState, EnterConfirm, LoopTabPort};

        let edge = "─".repeat(80);
        // Clears box to empty on Enter WITHOUT emitting any new Working report.
        let after = format!("'\\033[2J\\033[H{edge}\\r\\n❯ \\r\\n{edge}\\r\\nready\\033[2;3H'");
        let (state, info) = spawn_responder_claude_box_in_daemon(&after);
        state.apply_asking_snapshot(Some(&[]));
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        assert_eq!(before.question, crate::loops::QuestionState::None);
        assert!(before.live_job.is_some());
        port.paste_only("hello loop").expect("paste ok");

        let (confirm, _seq) = port.confirm_and_submit_enter();
        let after_obs = port.observe();
        assert_eq!(after_obs.live_job, before.live_job);
        assert!(
            matches!(after_obs.box_state, BoxState::Empty),
            "fixture must actually read Enter and clear box (got {})",
            box_state_kind(&after_obs.box_state),
        );
        assert_eq!(
            confirm,
            EnterConfirm::Unknown,
            "empty box without a new root Working report must return Unknown"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_enter_rejects_subtask_only_working_even_when_box_cleared() {
        use crate::loops::{BoxState, EnterConfirm, LoopTabPort};

        let edge = "─".repeat(80);
        // Clears box and emits ONLY a subtask Working (no new root Working).
        let after = format!(
            "'\\033]7501;id=sub1:state=working:app=claude-code\\007\\033[2J\\033[H{edge}\\r\\n❯ \\r\\n{edge}\\r\\nworking\\033[2;3H'"
        );
        let (state, info) = spawn_responder_claude_box_in_daemon(&after);
        state.apply_asking_snapshot(Some(&[]));
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        assert_eq!(before.question, crate::loops::QuestionState::None);
        assert!(before.live_job.is_some());
        port.paste_only("hello loop").expect("paste ok");

        let (confirm, _seq) = port.confirm_and_submit_enter();
        let after_obs = port.observe();
        assert_eq!(after_obs.live_job, before.live_job);
        assert!(
            matches!(after_obs.box_state, BoxState::Empty),
            "fixture must actually read Enter and clear box (got {})",
            box_state_kind(&after_obs.box_state),
        );
        assert_eq!(
            confirm,
            EnterConfirm::Unknown,
            "subtask-only Working without a new root Working must return Unknown"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_pre_enter_waits_briefly_for_delayed_verbatim_echo() {
        use crate::loops::LoopTabPort;

        let state = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        // Launch inside an independent foreground process group (`set -m`),
        // draw an empty box first with PTY echo/canonical mode disabled and a
        // bounded read timeout (2.0s). Only after reading the exact 22-byte
        // bracketed paste (`\x1b[200~hello loop\x1b[201~`) without waiting for
        // Enter does it wait 40ms and update row 2 in-place (no full-screen clear).
        let inner = format!(
            "stty -echo -icanon -isig min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               sleep 0.04; \
               printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
             else \
               printf '\\033[2;1H\\033[K❯ PASTE_MISMATCH\\033[2;17H'; \
             fi; \
             exec /bin/cat"
        );
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg",
            "rusterm-shell",
            &inner,
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn delayed echo responder");
        let before = wait_for_responder_ready(&state, &info, true);
        // Fresh sessions start with QuestionState::Unverifiable (fail-closed).
        // Inject an explicit synthetic snapshot confirming no open questions
        // and a synthetic trusted conversation producer.
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-delayed-echo".to_owned()))),
        );

        let port = state.loop_tab_port(info.id).expect("port");
        assert_eq!(port.observe().question, crate::loops::QuestionState::None);
        let pre_before = port.pre_enter_observe("hello loop");
        assert!(
            !pre_before.new_prompt_or_menu_or_shell,
            "baseline with explicit empty asking snapshot must not be blocked"
        );
        assert!(
            !pre_before.pasted_text_matches_verbatim,
            "fake TUI must not render expected text before receiving bracketed paste (has_live_job={}, report_seq={}, box_kind={})",
            pre_before.live_job.is_some(),
            before.report_seq,
            box_state_kind(&port.observe().box_state),
        );
        port.paste_only("hello loop").expect("paste ok");
        let pre_after = port.pre_enter_observe("hello loop");
        let obs_after = port.observe();
        assert!(
            !pre_after.new_prompt_or_menu_or_shell,
            "delayed echo check must remain unblocked (box_kind={}, has_live_job={})",
            box_state_kind(&obs_after.box_state),
            obs_after.live_job.is_some(),
        );
        assert!(
            pre_after.pasted_text_matches_verbatim,
            "bounded wait inside pre_enter_observe must catch short delayed verbatim echo (box_kind={}, report_seq={}, has_live_job={}, blocked={})",
            box_state_kind(&obs_after.box_state),
            obs_after.report_seq,
            obs_after.live_job.is_some(),
            pre_after.new_prompt_or_menu_or_shell,
        );
        assert!(
            !port
                .pre_enter_observe("different text")
                .pasted_text_matches_verbatim,
            "different non-empty text must never pass pre_enter_observe"
        );
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    fn spawn_empty_claude_tui_with_after_enter(
        after_enter_printf: &str,
    ) -> (Arc<DaemonState>, SessionInfo, crate::loops::TabObservation) {
        use crate::loops::{BoxState, LoopTabPort, QuestionState};

        let state = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
               enter=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
               if [ \"$enter\" = '0d' ]; then \
                 printf {after_enter_printf}; \
               else \
                 printf '\\033[2;1H\\033[K❯ ENTER_MISMATCH\\033[2;17H'; \
               fi; \
             else \
               printf '\\033[2;1H\\033[K❯ PASTE_MISMATCH\\033[2;17H'; \
             fi; \
             exec /bin/cat"
        );
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg",
            "rusterm-shell",
            &inner,
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn empty synthetic claude tui");
        let _ready = wait_for_responder_ready(&state, &info, true);
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-lock-test".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let obs = port.observe();
        assert_eq!(obs.question, QuestionState::None);
        assert_eq!(obs.box_state, BoxState::Empty);
        assert!(obs.live_job.is_some());
        assert_eq!(obs.conversation_id.as_deref(), Some("conv-lock-test"));
        (state, info, obs)
    }

    /// Reusable synthetic TUI for lock tests: starts from a truly **empty**
    /// Claude Code box inside an independent foreground process group (`set -m`),
    /// disables PTY echo/canonical mode with a bounded 2.0s read timeout,
    /// renders `❯ hello loop` ONLY after reading the exact 22-byte bracketed
    /// paste (`\x1b[200~hello loop\x1b[201~`), and emits root `Working` plus
    /// clears the box ONLY after reading a single Enter (`\r`, `0x0d`).
    fn spawn_empty_claude_tui_in_daemon(
    ) -> (Arc<DaemonState>, SessionInfo, crate::loops::TabObservation) {
        let after = "'\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[4;1H\\033[Kworking\\033[2;3H'";
        spawn_empty_claude_tui_with_after_enter(after)
    }

    #[test]
    fn managed_port_non_owner_cannot_confirm_or_release_owners_active_paste() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let port_a = state.loop_tab_port(info.id).expect("port A");
        let port_b = state.loop_tab_port(info.id).expect("port B");

        assert!(
            !port_a
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "fake TUI must stay empty before port A pastes"
        );
        port_a
            .paste_only("hello loop")
            .expect("port A acquires lock and pastes");
        assert!(
            port_a
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "fake TUI must echo exact pasted text after port A pastes"
        );

        // Non-owner port B must NOT confirm/consume port A's active paste.
        let (b_confirm, _b_seq) = port_b.confirm_and_submit_enter();
        assert_eq!(
            b_confirm,
            EnterConfirm::NotSent,
            "non-owner port B must not confirm or steal port A's active paste"
        );

        // Non-owner port B draining or dropping must NOT clear port A's active paste or lock.
        let _ = port_b.drain_buffered_human_keys();
        drop(port_b);

        // While port A still holds the lock, SendControlInput must be rejected.
        let ctrl_resp = dispatch_request(
            &state,
            DaemonRequest::SendControlInput {
                id: info.id,
                text: "clash".into(),
                submit: true,
            },
        );
        assert!(
            matches!(ctrl_resp, DaemonResponse::Error { .. }),
            "SendControlInput must be rejected while owner port A still holds lock"
        );

        // Only owner port A can still submit the single Enter and receive Confirmed.
        let (a_confirm, a_seq) = port_a.confirm_and_submit_enter();
        let after_obs = port_a.observe();
        assert_eq!(after_obs.live_job, before.live_job);
        assert_eq!(
            a_confirm,
            EnterConfirm::Confirmed,
            "owner port A must retain active paste after non-owner B confirm/drain/drop"
        );
        assert!(a_seq > before.report_seq);
        let _keys = port_a.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_owner_only_empty_to_paste_to_enter_confirms_once() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let port_a = state.loop_tab_port(info.id).expect("port A");

        assert!(
            !port_a
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "fake TUI must stay empty before port A pastes"
        );
        port_a
            .paste_only("hello loop")
            .expect("port A acquires lock and pastes");
        assert!(
            port_a
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "fake TUI must echo exact pasted text after port A pastes"
        );

        let (a_confirm, a_seq) = port_a.confirm_and_submit_enter();
        let after_obs = port_a.observe();
        assert_eq!(after_obs.live_job, before.live_job);
        assert_eq!(
            a_confirm,
            EnterConfirm::Confirmed,
            "owner-only empty->paste->single Enter must confirm once"
        );
        assert!(a_seq > before.report_seq);
        let _keys = port_a.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_paste_only_rechecks_question_after_acquiring_lock() {
        use crate::loops::LoopTabPort;

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");

        // New question arrives between observe() and paste_only().
        state.apply_asking_snapshot(Some(&[info.id]));
        assert!(
            port.paste_only("blocked by question").is_err(),
            "paste_only must re-check question_state under lock and refuse when asking"
        );
        let _ = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_paste_only_rechecks_draft_after_acquiring_lock() {
        use crate::loops::LoopTabPort;

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");

        // Half-written user draft arrives between observe() and paste_only().
        let transport = state.get_transport(info.id).expect("transport");
        transport.write_user(b"my draft").expect("user draft");
        assert!(
            port.paste_only("blocked by draft").is_err(),
            "paste_only must re-check draft/half-written input under lock and refuse without clearing"
        );
        let _ = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_buffers_human_keys_in_order_during_active_delivery() {
        use crate::loops::LoopTabPort;

        let (state, info, _obs) = spawn_empty_claude_tui_in_daemon();
        let port = state.loop_tab_port(info.id).expect("port");

        port.paste_only("hello loop").expect("paste ok");

        // Real human keystrokes arriving while delivery lock is held must be
        // buffered in exact arrival order and returned on drain.
        let _ = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"xy"),
            },
        );
        let _ = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"z"),
            },
        );
        let drained = port.drain_buffered_human_keys();
        assert_eq!(
            drained, b"xyz",
            "human keystrokes typed during active delivery must be preserved in order"
        );
        state.shutdown();
    }

    #[test]
    fn managed_port_non_owner_drain_and_drop_keeps_owners_active_paste_and_lock() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let port_a = state.loop_tab_port(info.id).expect("port A");
        let port_b = state.loop_tab_port(info.id).expect("port B");

        assert!(
            !port_a
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "fake TUI must stay empty before port A pastes"
        );
        port_a
            .paste_only("hello loop")
            .expect("port A acquires lock and pastes");
        assert!(
            port_a
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "fake TUI must echo exact pasted text after port A pastes"
        );

        // Non-owner port B does NOT call confirm; it only drains and drops.
        // It must NOT release port A's lock, clear loop_delivery_active, or steal keys.
        let b_keys = port_b.drain_buffered_human_keys();
        assert!(
            b_keys.is_empty(),
            "non-owner port B must not drain keys belonging to owner port A"
        );
        drop(port_b);

        let ctrl_resp = dispatch_request(
            &state,
            DaemonRequest::SendControlInput {
                id: info.id,
                text: "clash".into(),
                submit: true,
            },
        );
        assert!(
            matches!(ctrl_resp, DaemonResponse::Error { .. }),
            "SendControlInput must still be rejected while owner port A holds lock"
        );

        // Owner port A must still be able to submit the single Enter and confirm.
        let (a_confirm, a_seq) = port_a.confirm_and_submit_enter();
        let after_obs = port_a.observe();
        assert_eq!(after_obs.live_job, before.live_job);
        assert_eq!(
            a_confirm,
            EnterConfirm::Confirmed,
            "owner port A must retain active paste after non-owner B drain and drop"
        );
        assert!(a_seq > before.report_seq);
        let _keys = port_a.drain_buffered_human_keys();
        state.shutdown();
    }

    type SaveHook = Box<dyn FnMut(usize, &crate::loops::LoopSnapshot) + Send>;
    type MutableConvDriverSetup = (
        Arc<DaemonState>,
        SessionInfo,
        Arc<Mutex<Option<String>>>,
        crate::loops::DaemonLoopDriver,
        String,
        crate::loops::TabObservation,
    );
    type ConvSlot = Arc<Mutex<Option<Arc<Mutex<Option<String>>>>>>;
    type StateSlot = Arc<Mutex<Option<(Arc<DaemonState>, SessionInfo, i32)>>>;

    struct TargetHookStore {
        saved: Mutex<Vec<crate::loops::LoopSnapshot>>,
        on_save: Mutex<Option<SaveHook>>,
    }

    impl TargetHookStore {
        fn new<F>(on_save: F) -> Self
        where
            F: FnMut(usize, &crate::loops::LoopSnapshot) + Send + 'static,
        {
            Self {
                saved: Mutex::new(Vec::new()),
                on_save: Mutex::new(Some(Box::new(on_save))),
            }
        }
    }

    impl crate::loops::LoopStore for TargetHookStore {
        fn save(
            &self,
            snapshot: &crate::loops::LoopSnapshot,
        ) -> Result<(), crate::loops::LoopError> {
            let count = {
                let mut guard = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
                guard.push(snapshot.clone());
                guard.len()
            };
            if let Some(cb) = self
                .on_save
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
            {
                cb(count, snapshot);
            }
            Ok(())
        }

        fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
            Ok(crate::loops::SnapshotLoadResult {
                snapshot: crate::loops::LoopSnapshot::default(),
                corrupt_backup: None,
                warning: None,
            })
        }
    }

    fn setup_driver_with_mutable_conv(
        on_save: impl FnMut(usize, &crate::loops::LoopSnapshot) + Send + 'static,
    ) -> MutableConvDriverSetup {
        use crate::loops::{
            CallerContext, DaemonLoopDriver, LoopBinding, LoopEngine, LoopTabPort, NewLoopSpec,
        };

        let (state, info, _init_obs) = spawn_empty_claude_tui_in_daemon();
        let active_conv = Arc::new(Mutex::new(Some("conv-a".to_owned())));
        let conv_cb = Arc::clone(&active_conv);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                conv_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
            })),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let obs = port.observe();
        assert_eq!(obs.conversation_id.as_deref(), Some("conv-a"));

        let mut engine = LoopEngine::new();
        let caller = CallerContext {
            channel: obs.channel.clone(),
            profile: obs.profile.clone(),
            verified: true,
        };
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs.channel.clone(),
                        profile: obs.profile.clone(),
                        tab_id: obs.tab_id.clone(),
                        conversation_id: "conv-a".to_owned(),
                    },
                    label: "target-test".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add loop");
        let store = Arc::new(TargetHookStore::new(on_save));
        let driver = DaemonLoopDriver::new(engine, store);
        (state, info, active_conv, driver, rec.id, obs)
    }

    #[test]
    fn daemon_driver_aborts_paste_and_enter_when_target_switches_during_inflight_save() {
        use crate::loops::{AttemptSource, LoopTabPort};

        let switched = Arc::new(Mutex::new(false));
        let switched_cb = Arc::clone(&switched);
        let conv_slot: ConvSlot = Arc::new(Mutex::new(None));
        let conv_slot_cb = Arc::clone(&conv_slot);

        let (state, info, active_conv, mut driver, loop_id, before) =
            setup_driver_with_mutable_conv(move |save_idx, _snap| {
                // Save #1 is the durable InFlight save inside begin_delivery,
                // strictly after initial observe() and before paste_only().
                if save_idx == 1 {
                    if let Some(conv) = conv_slot_cb
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_ref()
                    {
                        *conv.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some("conv-b".to_owned());
                        *switched_cb.lock().unwrap_or_else(PoisonError::into_inner) = true;
                    }
                }
            });
        *conv_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(active_conv);

        let port = state.loop_tab_port(info.id).expect("port");
        let run = driver
            .deliver_due_once(&loop_id, AttemptSource::Scheduled, 60_000, &port)
            .expect("driver completes safely");

        assert!(*switched.lock().unwrap_or_else(PoisonError::into_inner));
        assert!(
            !run.outcome.sent_enter,
            "target switch during InFlight save must send 0 Enter"
        );
        assert!(
            !port
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "target switch during InFlight save must send 0 paste (fake TUI echoes only on paste)"
        );
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "target switch during InFlight save must not advance report_seq"
        );
        state.shutdown();
    }

    #[test]
    fn daemon_driver_aborts_enter_and_holds_when_target_or_question_changes_during_intent_save() {
        use crate::loops::{AttemptOutcome, AttemptSource, BoxState, LoopTabPort};

        let switched = Arc::new(Mutex::new(false));
        let switched_cb = Arc::clone(&switched);
        let conv_slot: ConvSlot = Arc::new(Mutex::new(None));
        let conv_slot_cb = Arc::clone(&conv_slot);

        let (state, info, active_conv, mut driver, loop_id, before) =
            setup_driver_with_mutable_conv(move |save_idx, _snap| {
                // Save #2 is the pre-Enter InFlight intent save, strictly after
                // pre_enter_observe() returned and before confirm_enter() runs.
                if save_idx == 2 {
                    if let Some(conv) = conv_slot_cb
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_ref()
                    {
                        *conv.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some("conv-b".to_owned());
                        *switched_cb.lock().unwrap_or_else(PoisonError::into_inner) = true;
                    }
                }
            });
        *conv_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(active_conv);

        let port = state.loop_tab_port(info.id).expect("port");
        let run = driver
            .deliver_due_once(&loop_id, AttemptSource::Scheduled, 60_000, &port)
            .expect("driver completes safely");
        let after_obs = port.observe();

        assert!(*switched.lock().unwrap_or_else(PoisonError::into_inner));
        assert!(
            !run.outcome.sent_enter,
            "target switch during pre-Enter intent save must send 0 Enter"
        );
        assert_eq!(
            run.outcome.attempt.outcome,
            AttemptOutcome::UnknownAfterCrash,
            "aborted pre-Enter must remain pending review (never blindly retried)"
        );
        assert_eq!(
            after_obs.report_seq, before.report_seq,
            "target switch during pre-Enter intent save must not emit Working"
        );
        assert!(
            matches!(after_obs.box_state, BoxState::Draft(ref s) if s == "hello loop"),
            "aborted pre-Enter must leave pasted text untouched without clearing"
        );
        state.shutdown();
    }

    #[test]
    fn daemon_driver_delivers_once_when_target_stays_unchanged_end_to_end() {
        use crate::loops::{AttemptOutcome, AttemptSource, LoopTabPort};

        let (state, info, _active_conv, mut driver, loop_id, before) =
            setup_driver_with_mutable_conv(|_idx, _snap| {});
        let port = state.loop_tab_port(info.id).expect("port");

        let run = driver
            .deliver_due_once(&loop_id, AttemptSource::Scheduled, 60_000, &port)
            .expect("driver delivers cleanly");
        let after_obs = port.observe();

        assert_eq!(run.outcome.attempt.outcome, AttemptOutcome::Delivered);
        assert!(run.outcome.sent_enter);
        assert!(run.enter_report_seq.is_some_and(|s| s > before.report_seq));
        assert_eq!(after_obs.live_job, before.live_job);
        state.shutdown();
    }

    struct CaptureFile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl CaptureFile {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

            static SEQ: AtomicU64 = AtomicU64::new(0);
            let base = std::env::temp_dir();
            for _ in 0..64 {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let dir = base.join(format!(
                    "rusterm-loop-keys-{}-{label}-{nanos}-{n}",
                    std::process::id(),
                ));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {
                        let path = dir.join("pty_in.bin");
                        match fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&path)
                        {
                            Ok(_) => return Self { dir, path },
                            Err(err) => {
                                let _ = fs::remove_dir_all(&dir);
                                panic!("create exclusive capture file failed: {err}");
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("create isolated 0700 capture dir failed: {err}"),
                }
            }
            panic!("failed to allocate unique 0700 capture dir after 64 attempts");
        }

        fn read_bytes(&self) -> Vec<u8> {
            fs::read(&self.path).unwrap_or_default()
        }

        fn wait_for_len(&self, min_len: usize, timeout: Duration) -> Vec<u8> {
            let deadline = Instant::now() + timeout;
            loop {
                let bytes = self.read_bytes();
                if bytes.len() >= min_len || Instant::now() >= deadline {
                    return bytes;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for CaptureFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_dir(&self.dir);
        }
    }

    fn spawn_capture_cat_in_daemon(label: &str) -> (Arc<DaemonState>, SessionInfo, CaptureFile) {
        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let cap_arg = capture.path.to_str().expect("utf8 capture path");
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "stty -echo -icanon -isig -icrnl || exit 1; exec /bin/cat >> \"$1\"",
            "rusterm-cap",
            cap_arg,
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn capture cat in daemon");
        (state, info, capture)
    }

    #[test]
    fn daemon_driver_delivers_buffered_human_keys_to_pty_in_order_before_post_delivery_key() {
        use crate::loops::{
            AttemptOutcome, AttemptSource, BoxState, CallerContext, DaemonLoopDriver, LoopBinding,
            LoopEngine, LoopTabPort, NewLoopSpec, QuestionState,
        };

        let capture = CaptureFile::new("driver-order");
        let state = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        // Empty Claude box -> expects exact 22-byte paste -> echoes draft ->
        // reads single Enter (0x0d) -> emits Working & clears box -> appends
        // every subsequent byte received on stdin directly to positional "$1".
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
               enter=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
               if [ \"$enter\" = '0d' ]; then \
                 printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[4;1H\\033[Kworking\\033[2;3H'; \
                 stty -echo -icanon -isig -icrnl min 1 time 0; \
                 exec /bin/cat >> \"$1\"; \
               fi; \
             fi; \
             exec /bin/cat"
        );
        let cap_arg = capture.path.to_str().expect("utf8 capture path");
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg \"$2\"",
            "rusterm-shell",
            &inner,
            cap_arg,
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn capturing responder");
        let _ready = wait_for_responder_ready(&state, &info, true);
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-keys".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let obs = port.observe();
        assert_eq!(obs.question, QuestionState::None);
        assert_eq!(obs.box_state, BoxState::Empty);

        let mut engine = LoopEngine::new();
        let caller = CallerContext {
            channel: obs.channel.clone(),
            profile: obs.profile.clone(),
            verified: true,
        };
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs.channel.clone(),
                        profile: obs.profile.clone(),
                        tab_id: obs.tab_id.clone(),
                        conversation_id: "conv-keys".to_owned(),
                    },
                    label: "keys-order".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add loop");
        let store = Arc::new(TargetHookStore::new(|_, _| {}));
        let mut driver = DaemonLoopDriver::new(engine, store);

        let state_hook = Arc::clone(&state);
        let sid = info.id;
        let run = driver
            .deliver_due_once_with_hook(
                &rec.id,
                AttemptSource::Scheduled,
                60_000,
                &port,
                move |_engine, _port| {
                    let _ = dispatch_request(
                        &state_hook,
                        DaemonRequest::WriteUser {
                            id: sid,
                            bytes_b64: BASE64.encode(b"xy"),
                        },
                    );
                    let _ = dispatch_request(
                        &state_hook,
                        DaemonRequest::WriteUser {
                            id: sid,
                            bytes_b64: BASE64.encode(b"z"),
                        },
                    );
                },
            )
            .expect("driver completes");
        assert_eq!(run.outcome.attempt.outcome, AttemptOutcome::Delivered);

        // Key arriving right after delivery ends must come AFTER `xyz`, never overtake.
        let _ = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"w"),
            },
        );
        let received = capture.wait_for_len(4, Duration::from_secs(2));
        assert_eq!(
            received, b"xyzw",
            "PTY must receive buffered human keys `xyz` followed by post-delivery `w` without drop or overtake"
        );
        state.shutdown();
    }

    #[test]
    fn loop_delivery_guard_drop_replays_buffered_human_keys_to_pty() {
        let (state, info, capture) = spawn_capture_cat_in_daemon("guard-drop");

        {
            let _guard = state
                .try_acquire_loop_delivery_lock(info.id)
                .expect("acquire direct guard");
            let r1 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"xy"),
                },
            );
            let r2 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"z"),
                },
            );
            assert!(matches!(r1, DaemonResponse::Ok));
            assert!(matches!(r2, DaemonResponse::Ok));
        }

        // Send a key right after the direct RAII guard drops.
        let r3 = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"w"),
            },
        );
        assert!(matches!(r3, DaemonResponse::Ok));

        let received = capture.wait_for_len(4, Duration::from_secs(2));
        assert_eq!(
            received, b"xyzw",
            "dropping direct LoopDeliveryGuard must replay buffered `xyz` to PTY before `w`"
        );
        state.shutdown();
    }

    #[test]
    fn write_user_after_session_close_reports_error_explicitly() {
        let (state, info, _capture) = spawn_capture_cat_in_daemon("closed-pipe");
        state.close_session(info.id);

        let resp = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"abc"),
            },
        );
        assert!(
            matches!(resp, DaemonResponse::Error { .. }),
            "writing to a closed session must explicitly return an error, never swallow silently"
        );
        state.shutdown();
    }

    #[test]
    fn replay_after_temporary_would_block_flushes_once_without_new_key_or_double_seq() {
        let (state, info, capture) = spawn_capture_cat_in_daemon("wouldblock-flush");
        let session = state.get_managed(info.id).expect("session");
        let transport = state.get_transport(info.id).expect("transport");
        let seq_before = transport.user_input_seq();

        {
            let _guard = state
                .try_acquire_loop_delivery_lock(info.id)
                .expect("acquire lock");
            let r1 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"xy"),
                },
            );
            let r2 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"z"),
                },
            );
            assert!(matches!(r1, DaemonResponse::Ok));
            assert!(matches!(r2, DaemonResponse::Ok));
            assert_eq!(transport.user_input_seq(), seq_before + 2);
            session
                .transport
                .terminal()
                .set_test_force_would_block(true);
        }

        // While FIFO is temporarily blocked, bytes are retained and NOT written yet.
        assert!(capture.read_bytes().is_empty());
        assert_eq!(transport.user_input_seq(), seq_before + 2);

        // FIFO becomes writable again: NO new WriteUser and NO manual retry!
        session
            .transport
            .terminal()
            .set_test_force_would_block(false);
        let received = capture.wait_for_len(3, Duration::from_secs(1));
        assert_eq!(
            received, b"xyz",
            "buffered keys must flush automatically once FIFO becomes writable again"
        );
        assert_eq!(
            transport.user_input_seq(),
            seq_before + 2,
            "automatic replay must never double-count user_input_seq"
        );
        state.shutdown();
    }

    #[test]
    fn write_user_between_lock_check_and_write_cannot_interleave_with_loop_delivery() {
        let (state, info, _capture) = spawn_capture_cat_in_daemon("race-interleave");
        let session = state.get_managed(info.id).expect("session");

        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_cb = Arc::clone(&entered);
        let release_cb = Arc::clone(&release);
        *session
            .before_unheld_write_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            {
                let (lock, cv) = &*entered_cb;
                *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
                cv.notify_all();
            }
            let (lock, cv) = &*release_cb;
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !*guard {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = cv
                    .wait_timeout(guard, deadline - now)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next;
            }
        }));

        let state_bg = Arc::clone(&state);
        let sid = info.id;
        let writer = thread::spawn(move || {
            dispatch_request(
                &state_bg,
                DaemonRequest::WriteUser {
                    id: sid,
                    bytes_b64: BASE64.encode(b"H"),
                },
            )
        });

        // Wait until WriteUser has passed `*held == false` and paused right before write_user.
        let reached_hook = {
            let (lock, cv) = &*entered;
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !*guard {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = cv
                    .wait_timeout(guard, deadline - now)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next;
            }
            *guard
        };
        assert!(
            reached_hook,
            "WriteUser must reach the bounded synchronization hook between lock check and write"
        );

        // Non-blocking probe of the actual shared `loop_delivery_held` mutex:
        // avoids self-deadlock once WriteUser holds the mutex across write_user.
        let lock_unavailable = match session.loop_delivery_held.try_lock() {
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(p)) => *p.into_inner(),
            Ok(g) => *g,
        };
        // Release the paused WriteUser thread before asserting so we never leak a waiter.
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
            cv.notify_all();
        }
        let write_resp = writer.join().expect("writer thread joined");
        assert!(matches!(write_resp, DaemonResponse::Ok));
        assert!(
            lock_unavailable,
            "loop delivery lock must be unavailable while an unbuffered WriteUser is in flight between lock check and write"
        );
        assert!(
            state.try_acquire_loop_delivery_lock(info.id).is_some(),
            "loop delivery lock must be acquirable again after WriteUser completes"
        );
        state.shutdown();
    }

    #[test]
    fn write_user_on_would_block_with_leftover_does_not_both_retain_and_return_retryable_error() {
        let (state, info, capture) = spawn_capture_cat_in_daemon("wouldblock-dup");
        let session = state.get_managed(info.id).expect("session");
        let transport = state.get_transport(info.id).expect("transport");
        let seq_before = transport.user_input_seq();

        {
            let _guard = state
                .try_acquire_loop_delivery_lock(info.id)
                .expect("acquire lock");
            let r1 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"a"),
                },
            );
            assert!(matches!(r1, DaemonResponse::Ok));
            session
                .transport
                .terminal()
                .set_test_force_would_block(true);
        }

        let seq_after_a = transport.user_input_seq();
        assert_eq!(seq_after_a, seq_before + 1);

        let r2 = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"b"),
            },
        );
        let session_queue_bytes: Vec<u8> = session
            .buffered_human_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .flat_map(|b| b.iter().copied())
            .collect();
        let reserve_bytes = session.transport.terminal().test_deferred_replay_bytes();

        if matches!(r2, DaemonResponse::Error { .. }) {
            // If caller receives an error (and may retry `b`), `b` must NOT
            // have been retained or counted in either queue layer, while the
            // earlier accepted `a` stays preserved intact once.
            assert_eq!(
                transport.user_input_seq(),
                seq_after_a,
                "rejected WriteUser must not increment user_input_seq while returning Error"
            );
            assert!(
                session_queue_bytes.is_empty(),
                "session buffered_human_keys must not retain rejected `b`"
            );
            assert_eq!(
                reserve_bytes, b"a",
                "Terminal.deferred_replay must retain exactly the earlier accepted `a` (no `b`)"
            );
            // Unblock FIFO with no new WriteUser: synthetic PTY must receive only `a` once.
            session
                .transport
                .terminal()
                .set_test_force_would_block(false);
            let received = capture.wait_for_len(1, Duration::from_secs(1));
            assert_eq!(
                received, b"a",
                "PTY must receive only `a` once after unblocking"
            );
            assert_eq!(transport.user_input_seq(), seq_after_a);
        } else {
            session
                .transport
                .terminal()
                .set_test_force_would_block(false);
            let received = capture.wait_for_len(2, Duration::from_secs(1));
            assert_eq!(received, b"ab");
            assert_eq!(transport.user_input_seq(), seq_before + 2);
        }
        state.shutdown();
    }

    #[test]
    fn second_delivery_lock_while_reserve_is_full_does_not_strand_accepted_keys() {
        let (state, info, capture) = spawn_capture_cat_in_daemon("reserve-full");
        let session = state.get_managed(info.id).expect("session");
        let payload = vec![b'A'; MAX_BUFFERED_HUMAN_KEYS];

        {
            let _guard1 = state
                .try_acquire_loop_delivery_lock(info.id)
                .expect("acquire guard1");
            let resp = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(&payload),
                },
            );
            assert!(matches!(resp, DaemonResponse::Ok));
            session
                .transport
                .terminal()
                .set_test_force_would_block(true);
        }

        // First 64 KiB is now filling Terminal.deferred_replay.
        assert_eq!(
            session
                .transport
                .terminal()
                .test_deferred_replay_bytes()
                .len(),
            MAX_BUFFERED_HUMAN_KEYS
        );

        let guard2 = state.try_acquire_loop_delivery_lock(info.id);
        if let Some(g2) = guard2 {
            // If a second lock IS allowed while reserve is full, any accepted
            // key must NOT be stranded forever in session.buffered_human_keys
            // once the FIFO becomes writable again (with no further WriteUser).
            let r_extra = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"x"),
                },
            );
            assert!(matches!(r_extra, DaemonResponse::Ok));
            drop(g2);
            session
                .transport
                .terminal()
                .set_test_force_would_block(false);
            let received =
                capture.wait_for_len(MAX_BUFFERED_HUMAN_KEYS + 1, Duration::from_secs(2));
            let stranded = session
                .buffered_human_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len();
            assert_eq!(
                stranded, 0,
                "accepted key must not remain stranded in session.buffered_human_keys"
            );
            assert_eq!(
                received.len(),
                MAX_BUFFERED_HUMAN_KEYS + 1,
                "all accepted bytes including `x` must arrive without another WriteUser"
            );
        } else {
            session
                .transport
                .terminal()
                .set_test_force_would_block(false);
        }
        state.shutdown();
    }

    #[test]
    fn deferred_replay_preserves_terminal_seq_and_ends_line() {
        let (state, info, capture) = spawn_capture_cat_in_daemon("deferred-ends-line");
        let session = state.get_managed(info.id).expect("session");
        let (raw_seq_before, ends_line_before) = session.transport.terminal().test_input_typed();
        assert!(ends_line_before);

        {
            let _guard = state
                .try_acquire_loop_delivery_lock(info.id)
                .expect("acquire lock");
            let resp = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"half"),
                },
            );
            assert!(matches!(resp, DaemonResponse::Ok));
            session
                .transport
                .terminal()
                .set_test_force_would_block(true);
        }

        let (raw_seq_after, ends_line_after) = session.transport.terminal().test_input_typed();
        assert_eq!(
            raw_seq_after,
            raw_seq_before + 1,
            "deferred_replay must advance terminal raw input seq just like Input::take"
        );
        assert!(
            !ends_line_after,
            "deferred_replay of half-line `half` must set ends_line=false just like Input::take"
        );

        session
            .transport
            .terminal()
            .set_test_force_would_block(false);
        let received = capture.wait_for_len(4, Duration::from_secs(1));
        assert_eq!(received, b"half");
        state.shutdown();
    }

    #[test]
    fn write_user_while_lock_held_after_terminal_closed_rejects_and_does_not_count() {
        let (state, info, _capture) = spawn_capture_cat_in_daemon("closed-while-held");
        let session = state.get_managed(info.id).expect("session");
        let transport = state.get_transport(info.id).expect("transport");
        let seq_before = transport.user_input_seq();

        let _guard = state
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire lock");
        session.transport.terminal().test_close_input();

        let resp = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"late"),
            },
        );
        assert!(
            matches!(resp, DaemonResponse::Error { .. }),
            "non-empty WriteUser to a permanently closed terminal must be rejected even while lock is held"
        );
        assert_eq!(
            transport.user_input_seq(),
            seq_before,
            "rejected WriteUser on closed terminal must not increment user_input_seq"
        );
        state.shutdown();
    }

    #[test]
    fn write_user_empty_batches_while_lock_held_do_not_allocate_or_count() {
        let (state, info, _capture) = spawn_capture_cat_in_daemon("empty-batches");
        let session = state.get_managed(info.id).expect("session");
        let transport = state.get_transport(info.id).expect("transport");
        let seq_before = transport.user_input_seq();

        let _guard = state
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire lock");
        for _ in 0..16 {
            let resp = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: String::new(),
                },
            );
            assert!(matches!(resp, DaemonResponse::Ok));
        }
        assert_eq!(
            transport.user_input_seq(),
            seq_before,
            "empty WriteUser batches must never increment user_input_seq"
        );
        let q_len = session
            .buffered_human_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert_eq!(
            q_len, 0,
            "empty WriteUser batches must not allocate queue entries while lock is held"
        );
        state.shutdown();
    }

    #[test]
    fn daemon_driver_aborts_paste_when_state_becomes_busy_or_error_or_ack_during_inflight_save() {
        use crate::loops::{AttemptSource, LoopTabPort};

        enum Mutator {
            Osc(&'static str),
            Ack,
            Question,
        }

        let cases = [
            (
                "root-working",
                Mutator::Osc("state=working:app=claude-code"),
            ),
            (
                "root-blocked",
                Mutator::Osc("state=blocked:app=claude-code"),
            ),
            (
                "subtask-working",
                Mutator::Osc("id=sub1:state=working:app=claude-code"),
            ),
            ("root-error", Mutator::Osc("state=error:app=claude-code")),
            ("ack-idle", Mutator::Ack),
            ("new-question", Mutator::Question),
        ];

        for (name, mutator) in cases {
            let state_slot: StateSlot = Arc::new(Mutex::new(None));
            let state_slot_cb = Arc::clone(&state_slot);
            let applied = Arc::new(Mutex::new(false));
            let applied_cb = Arc::clone(&applied);

            let (state, info, _active_conv, mut driver, loop_id, _before) =
                setup_driver_with_mutable_conv(move |save_idx, _snap| {
                    // Save #1 is the durable InFlight save inside begin_delivery,
                    // strictly after observe() and before paste_only_for_target().
                    if save_idx == 1 {
                        if let Some((st, inf, pgid)) = state_slot_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .as_ref()
                        {
                            let session = st.get_managed(inf.id).expect("session");
                            match mutator {
                                Mutator::Osc(body) => {
                                    session
                                        .transport
                                        .terminal()
                                        .test_apply_osc_status(body, Some(*pgid));
                                }
                                Mutator::Ack => {
                                    session.transport.acknowledge_status();
                                }
                                Mutator::Question => {
                                    st.apply_asking_snapshot(Some(&[inf.id]));
                                }
                            }
                            *applied_cb.lock().unwrap_or_else(PoisonError::into_inner) = true;
                        }
                    }
                });
            let port = state.loop_tab_port(info.id).expect("port");
            let pgid = port.observe().live_job.expect("live_job").job_id as i32;
            *state_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((Arc::clone(&state), info.clone(), pgid));

            let run = driver
                .deliver_due_once(&loop_id, AttemptSource::Scheduled, 60_000, &port)
                .expect("driver completes safely");

            assert!(
                *applied.lock().unwrap_or_else(PoisonError::into_inner),
                "case {name}: mutator must have fired during InFlight save"
            );
            assert!(
                !run.outcome.sent_enter,
                "case {name}: busy/error/ack/question during InFlight save must send 0 Enter"
            );
            assert!(
                !port
                    .pre_enter_observe("hello loop")
                    .pasted_text_matches_verbatim,
                "case {name}: busy/error/ack/question during InFlight save must send 0 paste"
            );
            state.shutdown();
        }
    }

    #[test]
    fn daemon_driver_aborts_enter_when_state_becomes_busy_during_intent_save() {
        use crate::loops::{AttemptOutcome, AttemptSource, BoxState, LoopTabPort};

        let cases = [
            ("root-working", "state=working:app=claude-code"),
            ("subtask-working", "id=sub1:state=working:app=claude-code"),
        ];

        for (name, body) in cases {
            let state_slot: StateSlot = Arc::new(Mutex::new(None));
            let state_slot_cb = Arc::clone(&state_slot);
            let applied = Arc::new(Mutex::new(false));
            let applied_cb = Arc::clone(&applied);

            let (state, info, _active_conv, mut driver, loop_id, _before) =
                setup_driver_with_mutable_conv(move |save_idx, _snap| {
                    // Save #2 is the pre-Enter intent save, strictly after
                    // pre_enter_observe() and before confirm_and_submit_enter_for_target().
                    if save_idx == 2 {
                        if let Some((st, inf, pgid)) = state_slot_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .as_ref()
                        {
                            let session = st.get_managed(inf.id).expect("session");
                            session
                                .transport
                                .terminal()
                                .test_apply_osc_status(body, Some(*pgid));
                            *applied_cb.lock().unwrap_or_else(PoisonError::into_inner) = true;
                        }
                    }
                });
            let port = state.loop_tab_port(info.id).expect("port");
            let pgid = port.observe().live_job.expect("live_job").job_id as i32;
            *state_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((Arc::clone(&state), info.clone(), pgid));

            let run = driver
                .deliver_due_once(&loop_id, AttemptSource::Scheduled, 60_000, &port)
                .expect("driver completes safely");
            let after_obs = port.observe();

            assert!(
                *applied.lock().unwrap_or_else(PoisonError::into_inner),
                "case {name}: mutator must have fired during intent save"
            );
            assert!(
                !run.outcome.sent_enter,
                "case {name}: busy/subtask state during pre-Enter intent save must send 0 Enter"
            );
            assert_eq!(
                run.outcome.attempt.outcome,
                AttemptOutcome::UnknownAfterCrash,
                "case {name}: aborted pre-Enter must remain pending review"
            );
            assert!(
                matches!(after_obs.box_state, BoxState::Draft(ref s) if s == "hello loop"),
                "case {name}: aborted pre-Enter must keep pasted text untouched in box"
            );
            state.shutdown();
        }
    }

    #[test]
    fn daemon_driver_does_not_confirm_enter_when_conversation_switches_during_confirm_poll() {
        use crate::loops::{
            AttemptOutcome, AttemptSource, BoxState, CallerContext, DaemonLoopDriver, LoopBinding,
            LoopEngine, LoopTabPort, NewLoopSpec, QuestionState,
        };

        // Safe isolated capture file (0700 dir, 0600 create_new file) passed as
        // positional "$1" so the synthetic child records the real 0x0d Enter
        // byte before emitting Working + cleared box.
        let enter_capture = CaptureFile::new("confirm-switch-enter");
        let state = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
               enter=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
               if [ \"$enter\" = '0d' ]; then \
                 printf '\\r' >> \"$1\"; \
                 sleep 0.04; \
                 printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[4;1H\\033[Kworking\\033[2;3H'; \
               else \
                 printf '\\033[2;1H\\033[K❯ ENTER_MISMATCH\\033[2;17H'; \
               fi; \
             else \
               printf '\\033[2;1H\\033[K❯ PASTE_MISMATCH\\033[2;17H'; \
             fi; \
             exec /bin/cat"
        );
        let cap_arg = enter_capture.path.to_str().expect("utf8 capture path");
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg \"$2\"",
            "rusterm-shell",
            &inner,
            cap_arg,
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn confirm-switch synthetic tui");
        let _ready = wait_for_responder_ready(&state, &info, true);
        state.apply_asking_snapshot(Some(&[]));

        let enter_path = enter_capture.path.clone();
        let switched_after_enter = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let switched_cb = Arc::clone(&switched_after_enter);
        // Causal switch: ALWAYS returns "conv-a" until the synthetic child has
        // actually received and recorded the real 0x0d Enter byte; ONLY then
        // reports "conv-b" on the same PID/generation while Working arrives.
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                if fs::read(&enter_path).is_ok_and(|b| !b.is_empty()) {
                    switched_cb.store(true, Ordering::Release);
                    Some("conv-b".to_owned())
                } else {
                    Some("conv-a".to_owned())
                }
            })),
        );

        let port = state.loop_tab_port(info.id).expect("port");
        let obs = port.observe();
        assert_eq!(obs.question, QuestionState::None);
        assert_eq!(obs.box_state, BoxState::Empty);
        assert_eq!(obs.conversation_id.as_deref(), Some("conv-a"));

        let mut engine = LoopEngine::new();
        let caller = CallerContext {
            channel: obs.channel.clone(),
            profile: obs.profile.clone(),
            verified: true,
        };
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs.channel.clone(),
                        profile: obs.profile.clone(),
                        tab_id: obs.tab_id.clone(),
                        conversation_id: "conv-a".to_owned(),
                    },
                    label: "confirm-switch".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add loop");
        let store = Arc::new(TargetHookStore::new(|_, _| {}));
        let mut driver = DaemonLoopDriver::new(engine, store);

        let run = driver
            .deliver_due_once(&rec.id, AttemptSource::Scheduled, 60_000, &port)
            .expect("driver completes safely");

        assert_eq!(
            enter_capture.wait_for_len(1, Duration::from_secs(1)),
            b"\r",
            "synthetic child must have received exactly 1 real 0x0d Enter byte"
        );
        assert!(
            switched_after_enter.load(Ordering::Acquire),
            "conversation must have switched to conv-b strictly after real Enter"
        );
        assert_eq!(
            run.outcome.attempt.outcome,
            AttemptOutcome::UnknownAfterCrash,
            "Working + empty box after same-PID conversation switched to conv-b must NOT confirm old conv-a as Delivered"
        );
        state.shutdown();
    }

    struct SocketDirGuard {
        dir: PathBuf,
        sock: PathBuf,
    }

    impl Drop for SocketDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.sock);
            let _ = fs::remove_dir(&self.dir);
        }
    }

    fn spawn_test_daemon_socket(
        state: Arc<DaemonState>,
        _label: &str,
    ) -> (SocketDirGuard, Arc<AtomicBool>, JoinHandle<()>) {
        use std::os::unix::fs::DirBuilderExt;

        static SEQ: AtomicU64 = AtomicU64::new(0);
        // Keep socket path well under macOS SUN_LEN (104 bytes) using an
        // atomic 0700 directory directly under /tmp with bounded retries.
        let guard = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = PathBuf::from(format!("/tmp/rlm-{}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {
                        let sock = dir.join("d.sock");
                        Some(SocketDirGuard { dir, sock })
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 socket dir failed: {e}"),
                }
            })
            .expect("allocate unique 0700 /tmp socket dir");
        let listener = UnixListener::bind(&guard.sock).expect("bind isolated uds socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking test listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let st = Arc::clone(&state);
                        let stop_w = Arc::clone(&stop_bg);
                        workers.push(thread::spawn(move || {
                            let Ok(mut writer) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            while !stop_w.load(Ordering::Acquire) {
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let trimmed = line.trim_end();
                                        if !trimmed.is_empty() {
                                            let req: DaemonRequest =
                                                match serde_json::from_str(trimmed) {
                                                    Ok(r) => r,
                                                    Err(_) => break,
                                                };
                                            let resp = dispatch_request_on_conn(
                                                &st,
                                                req,
                                                &mut reader,
                                                &mut writer,
                                            );
                                            if write_json_line(&mut writer, &resp).is_err() {
                                                break;
                                            }
                                        }
                                        line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        (guard, stop, server)
    }

    fn spawn_empty_msg_capture_box(state: &Arc<DaemonState>, capture: &CaptureFile) -> SessionInfo {
        let edge = "─".repeat(80);
        // Independent foreground group, echo/canonical/CRNL disabled, bounded
        // read timeout (2.0s). Every byte arriving on stdin is appended to
        // positional "$1" via `tee -a`. Only after exact 15-byte bracketed
        // `\x1b[200~MSG\x1b[201~` does it render `❯ MSG` in-place, and only
        // after exact `0x0d` Enter does it clear the box and emit Working.
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             got=$(dd bs=1 count=15 2>/dev/null | tee -a \"$1\" | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e4d53471b5b3230317e' ]; then \
               printf '\\033[2;1H\\033[K❯ MSG\\033[2;6H'; \
               enter=$(dd bs=1 count=1 2>/dev/null | tee -a \"$1\" | od -An -tx1 | tr -d '[:space:]'); \
               if [ \"$enter\" = '0d' ]; then \
                 printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[4;1H\\033[Kworking\\033[2;3H'; \
               fi; \
             fi; \
             stty -echo -icanon -isig -icrnl min 1 time 0; \
             exec /bin/cat >> \"$1\""
        );
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg \"$2\"",
            "rusterm-shell",
            &inner,
            capture.path.to_str().expect("utf8 path"),
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn synthetic claude box");
        let transport = state.get_transport(info.id).expect("transport");
        let notifier = state.status_notifier();
        let (lock, cv) = &*notifier;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !(transport.snapshot().cursor_cell.is_some()
            && crate::input_box::read(&transport.snapshot())
                .is_some_and(|b| b.content == crate::input_box::Content::Empty))
        {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = cv
                .wait_timeout(guard, (deadline - now).min(Duration::from_millis(20)))
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
        assert!(
            crate::input_box::read(&transport.snapshot())
                .is_some_and(|b| b.content == crate::input_box::Content::Empty),
            "synthetic box must be Empty before msg deliver test"
        );
        info
    }

    #[test]
    fn msg_deliver_via_daemon_socket_must_not_buffer_as_human_write_user_while_loop_holds_lock() {
        let capture = CaptureFile::new("msg-vs-loop");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (sock_guard, stop, server) = spawn_test_daemon_socket(Arc::clone(&state), "msg-lock");

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect test daemon client"),
        );
        let remote = crate::daemon_client::DaemonSessionTransport::new(client, info.id);
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();

        let guard = state
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire loop lock");

        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        let _answer = remote.deliver(msg);
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();
        drop(guard);

        let received = capture.wait_for_len(1, Duration::from_millis(200));
        stop.store(true, Ordering::Release);
        drop(remote);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert_eq!(
            seq_after, seq_before,
            "programmatic msg.send over daemon socket must NOT be counted as human WriteUser"
        );
        assert!(
            received.is_empty(),
            "programmatic msg.send arriving while loop holds lock must NOT be buffered and replayed into PTY"
        );
    }

    #[test]
    fn msg_deliver_via_daemon_socket_positive_control_sends_verbatim_order() {
        let capture = CaptureFile::new("msg-pos");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (sock_guard, stop, server) = spawn_test_daemon_socket(Arc::clone(&state), "msg-pos");

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect test daemon client"),
        );
        let remote = crate::daemon_client::DaemonSessionTransport::new(client, info.id);

        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        let _answer = remote.deliver(msg);

        let expected = b"\x1b[200~MSG\x1b[201~\r";
        let received = capture.wait_for_len(expected.len(), Duration::from_secs(2));
        stop.store(true, Ordering::Release);
        drop(remote);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert_eq!(
            received, expected,
            "positive msg.send over daemon socket must deliver exact bracketed paste + Enter"
        );
    }

    #[test]
    fn hello_info_missing_capabilities_defaults_false_and_legacy_fallback_works() {
        // 1. Legacy HelloInfo JSON without capability fields must default both to false.
        let legacy_json =
            r#"{"protocol_version":2,"daemon_pid":99,"uptime_secs":12,"session_count":1}"#;
        let parsed: HelloInfo = serde_json::from_str(legacy_json).expect("parse legacy hello");
        assert!(
            !parsed.supports_atomic_delivery,
            "missing supports_atomic_delivery must default to false"
        );
        assert!(
            !parsed.supports_loop_gate,
            "missing supports_loop_gate must default to false"
        );

        // 2. Mock UDS server closes without replying on EVERY Hello (including
        //    any safe pure-Hello retry). `connect_any_version` does not send
        //    Hello; `deliver()` sends the first Hello and must fail closed as
        //    NoAnswer with zero fallback and zero non-Hello requests.
        let drop_guard = {
            use std::os::unix::fs::DirBuilderExt;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = PathBuf::from(format!("/tmp/rld-{}-{nanos}", std::process::id()));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .expect("create 0700 drop dir");
            let sock = dir.join("d.sock");
            SocketDirGuard { dir, sock }
        };
        let drop_listener = UnixListener::bind(&drop_guard.sock).expect("bind drop listener");
        drop_listener
            .set_nonblocking(true)
            .expect("nonblocking drop listener");
        let drop_stop = Arc::new(AtomicBool::new(false));
        let drop_stop_srv = Arc::clone(&drop_stop);
        let saw_non_hello = Arc::new(AtomicBool::new(false));
        let saw_non_hello_srv = Arc::clone(&saw_non_hello);
        let hello_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hello_count_srv = Arc::clone(&hello_count);
        let drop_srv = thread::spawn(move || {
            let mut workers = Vec::new();
            while !drop_stop_srv.load(Ordering::Acquire) {
                match drop_listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let stop_w = Arc::clone(&drop_stop_srv);
                        let snh = Arc::clone(&saw_non_hello_srv);
                        let hc = Arc::clone(&hello_count_srv);
                        workers.push(thread::spawn(move || {
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            while !stop_w.load(Ordering::Acquire) {
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let trimmed = line.trim_end();
                                        if let Ok(req) =
                                            serde_json::from_str::<DaemonRequest>(trimmed)
                                        {
                                            if matches!(req, DaemonRequest::Hello { .. }) {
                                                hc.fetch_add(1, Ordering::AcqRel);
                                                // Drop without replying on every Hello.
                                                break;
                                            } else {
                                                snh.store(true, Ordering::Release);
                                                break;
                                            }
                                        }
                                        line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        let drop_client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&drop_guard.sock)
                .expect("connect drop client"),
        );
        let drop_remote =
            crate::daemon_client::DaemonSessionTransport::unread(drop_client, 1, None);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        let ans = drop_remote.deliver(msg);
        drop_stop.store(true, Ordering::Release);
        drop(drop_remote);
        let _ = drop_srv.join();
        drop(drop_guard);
        assert!(
            hello_count.load(Ordering::Acquire) >= 1,
            "deliver() must have sent a real Hello handshake before failing"
        );
        assert!(
            !saw_non_hello.load(Ordering::Acquire),
            "handshake drop must NOT fall back to legacy msg or send any non-Hello request"
        );
        assert!(
            matches!(
                ans,
                crate::deliver::Answer::Not {
                    why: crate::deliver::Why::NoAnswer,
                    stashed: false
                }
            ),
            "handshake error must fail closed as NoAnswer without legacy fallback (got {ans:?})"
        );
    }

    struct NoopTabHeard;
    impl crate::tab_input::Heard for NoopTabHeard {
        fn starts(&self, _writes: u64) {}
        fn ends(&self, _typed: bool, _look: bool) {}
        fn lost(&self, _bytes: usize, _why: &str) {}
    }

    #[test]
    fn tab_input_change_message_must_not_buffer_as_human_write_user_while_loop_holds_lock() {
        let capture = CaptureFile::new("tab-input-msg-lock");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), "tab-input-lock");

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect test daemon client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();

        let guard = state
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire loop lock");

        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue Change::Message");
        let _answer = reply_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("tab_input worker replied");

        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();
        drop(guard);

        let received = capture.wait_for_len(1, Duration::from_millis(200));
        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert_eq!(
            seq_after, seq_before,
            "window queue Change::Message while loop holds lock must NOT be counted as human WriteUser"
        );
        assert!(
            received.is_empty(),
            "window queue Change::Message while loop holds lock must NOT be buffered and replayed into PTY"
        );
    }

    #[test]
    fn deliver_message_reply_drop_must_not_retry_and_returns_unknown() {
        use std::os::unix::fs::DirBuilderExt;

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/rlr-{}-{n}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 reply-drop dir");
        let sock_guard = SocketDirGuard {
            sock: dir.join("d.sock"),
            dir,
        };
        let listener = UnixListener::bind(&sock_guard.sock).expect("bind reply-drop listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking reply-drop listener");

        let deliver_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deliver_count_srv = Arc::clone(&deliver_count);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let dc = Arc::clone(&deliver_count_srv);
                        let stop_w = Arc::clone(&stop_srv);
                        workers.push(thread::spawn(move || {
                            let Ok(mut writer) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            while !stop_w.load(Ordering::Acquire) {
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let trimmed = line.trim_end();
                                        if let Ok(req) =
                                            serde_json::from_str::<DaemonRequest>(trimmed)
                                        {
                                            match req {
                                                DaemonRequest::Hello { .. } => {
                                                    let hello = DaemonResponse::Hello(HelloInfo {
                                                        protocol_version: DAEMON_PROTOCOL_VERSION,
                                                        daemon_pid: 42,
                                                        uptime_secs: 1,
                                                        session_count: 1,
                                                        supports_atomic_delivery: true,
                                                        supports_delivery_auth: true,
                                                        supports_loop_gate: false,
                                                        supports_human_command_steps: false,
                                                    });
                                                    if write_json_line(&mut writer, &hello).is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                                DaemonRequest::DeliverMessage { .. } => {
                                                    // Simulate daemon executing DeliverMessage and
                                                    // dropping connection before sending the reply.
                                                    dc.fetch_add(1, Ordering::AcqRel);
                                                    break;
                                                }
                                                _ => {
                                                    if write_json_line(
                                                        &mut writer,
                                                        &DaemonResponse::Ok,
                                                    )
                                                    .is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect reply-drop client"),
        );
        let remote = crate::daemon_client::DaemonSessionTransport::unread(client, 1, None);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        let ans = remote.deliver(msg);

        stop.store(true, Ordering::Release);
        drop(remote);
        let _ = srv.join();
        drop(sock_guard);

        assert_eq!(
            deliver_count.load(Ordering::Acquire),
            1,
            "DeliverMessage MUST NOT be retried when reply is dropped after request was sent"
        );
        assert!(
            matches!(
                ans,
                crate::deliver::Answer::Not {
                    why: crate::deliver::Why::Unknown,
                    stashed: false
                }
            ),
            "lost reply after DeliverMessage must return Why::Unknown (got {ans:?})"
        );
    }

    #[test]
    fn legacy_hello_missing_capabilities_still_delivers_via_legacy_write_user() {
        use std::os::unix::fs::DirBuilderExt;

        let capture = CaptureFile::new("legacy-hello-msg");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/rll-{}-{n}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 legacy dir");
        let sock_guard = SocketDirGuard {
            sock: dir.join("d.sock"),
            dir,
        };
        let listener = UnixListener::bind(&sock_guard.sock).expect("bind legacy listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking legacy listener");

        let deliver_msg_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write_user_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dmc = Arc::clone(&deliver_msg_count);
        let wuc = Arc::clone(&write_user_count);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let st_srv = Arc::clone(&state);
        let srv = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let st = Arc::clone(&st_srv);
                        let dmc = Arc::clone(&dmc);
                        let wuc = Arc::clone(&wuc);
                        let stop_w = Arc::clone(&stop_srv);
                        workers.push(thread::spawn(move || {
                            let Ok(mut writer) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            while !stop_w.load(Ordering::Acquire) {
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let trimmed = line.trim_end();
                                        if let Ok(req) =
                                            serde_json::from_str::<DaemonRequest>(trimmed)
                                        {
                                            match req {
                                                DaemonRequest::Hello { .. } => {
                                                    // Legacy HelloInfo JSON omitting both capability fields.
                                                    let legacy = format!(
                                                        "{{\"kind\":\"hello\",\"protocol_version\":{DAEMON_PROTOCOL_VERSION},\"daemon_pid\":99,\"uptime_secs\":1,\"session_count\":1}}\n"
                                                    );
                                                    if writer.write_all(legacy.as_bytes()).is_err()
                                                        || writer.flush().is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                                DaemonRequest::DeliverMessage { .. } => {
                                                    dmc.fetch_add(1, Ordering::AcqRel);
                                                    let resp = dispatch_request_on_conn(
                                                &st,
                                                req,
                                                &mut reader,
                                                &mut writer,
                                            );
                                                    if write_json_line(&mut writer, &resp).is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                                DaemonRequest::WriteUser { .. } => {
                                                    wuc.fetch_add(1, Ordering::AcqRel);
                                                    let resp = dispatch_request_on_conn(
                                                &st,
                                                req,
                                                &mut reader,
                                                &mut writer,
                                            );
                                                    if write_json_line(&mut writer, &resp).is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                                _ => {
                                                    let resp = dispatch_request_on_conn(
                                                &st,
                                                req,
                                                &mut reader,
                                                &mut writer,
                                            );
                                                    if write_json_line(&mut writer, &resp).is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect legacy client"),
        );
        let remote = crate::daemon_client::DaemonSessionTransport::new(client, info.id);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        let _answer = remote.deliver(msg);

        let expected = b"\x1b[200~MSG\x1b[201~\r";
        let received = capture.wait_for_len(expected.len(), Duration::from_secs(2));
        stop.store(true, Ordering::Release);
        drop(remote);
        let _ = srv.join();
        state.shutdown();
        drop(sock_guard);

        assert_eq!(
            deliver_msg_count.load(Ordering::Acquire),
            0,
            "legacy daemon without supports_atomic_delivery must NOT receive DeliverMessage"
        );
        assert!(
            write_user_count.load(Ordering::Acquire) >= 1,
            "legacy daemon fallback must still use legacy WriteUser path"
        );
        assert_eq!(
            received, expected,
            "legacy daemon fallback must deliver exact bracketed MSG + Enter"
        );
    }

    #[test]
    fn deliver_message_respects_met_program_and_refuses_when_daemon_program_differs() {
        let capture = CaptureFile::new("msg-met-mismatch");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), "msg-met-mismatch");

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect test daemon client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();

        // Original window message met "other-agent", while live daemon tab runs "claude-code".
        let met = crate::deliver::Met::default();
        let _ = met.set("other-agent".to_owned());
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met,
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue Change::Message");
        let ans = reply_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reply received");
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();
        let received = capture.wait_for_len(1, Duration::from_millis(200));

        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert_eq!(seq_after, seq_before);
        assert!(
            matches!(ans, crate::deliver::Answer::Not { .. }),
            "DeliverMessage must refuse when original met program differs from live daemon app (got {ans:?})"
        );
        assert!(
            received.is_empty(),
            "DeliverMessage must send 0 bytes when original met program differs from live daemon app"
        );
    }

    #[test]
    fn deliver_message_with_mid_flight_cancelled_call_before_daemon_lock_must_not_send() {
        run_deliver_message_cancel_proxy_case("msg-mid-cancel", true);
    }

    #[test]
    fn deliver_message_through_same_proxy_without_cancel_delivers_once() {
        run_deliver_message_cancel_proxy_case("msg-proxy-ok", false);
    }

    fn run_deliver_message_cancel_proxy_case(label: &str, cancel_in_flight: bool) {
        use std::os::unix::fs::DirBuilderExt;

        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (real_guard, real_stop, real_server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("{label}-real"));

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/rlc-{}-{n}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 cancel proxy dir");
        let proxy_guard = SocketDirGuard {
            sock: dir.join("p.sock"),
            dir,
        };
        let listener = UnixListener::bind(&proxy_guard.sock).expect("bind cancel proxy");
        listener.set_nonblocking(true).expect("nonblocking proxy");

        let reached_deliver = Arc::new((Mutex::new(false), Condvar::new()));
        let release_deliver = Arc::new((Mutex::new(false), Condvar::new()));
        let upstream_finished_deliver = Arc::new(AtomicBool::new(false));
        let reached_srv = Arc::clone(&reached_deliver);
        let release_srv = Arc::clone(&release_deliver);
        let finished_srv = Arc::clone(&upstream_finished_deliver);
        let proxy_stop = Arc::new(AtomicBool::new(false));
        let proxy_stop_srv = Arc::clone(&proxy_stop);
        let real_sock = real_guard.sock.clone();
        let outer_deadline = Instant::now() + Duration::from_secs(8);
        let proxy = thread::spawn(move || {
            let mut workers = Vec::new();
            while !proxy_stop_srv.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(upstream) = UnixStream::connect(&real_sock) else {
                            continue;
                        };
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(3)));
                        // Allow up to 3s for real daemon `try_now` (150ms QUIET/BEFORE_ENTER)
                        // while bounding total worker lifetime by `outer_deadline` (8s).
                        let _ = upstream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = upstream.set_write_timeout(Some(Duration::from_secs(3)));
                        let reached = Arc::clone(&reached_srv);
                        let release = Arc::clone(&release_srv);
                        let finished = Arc::clone(&finished_srv);
                        let stop_w = Arc::clone(&proxy_stop_srv);
                        workers.push(thread::spawn(move || {
                            let Ok(client_clone) = client.try_clone() else {
                                return;
                            };
                            let Ok(upstream_clone) = upstream.try_clone() else {
                                return;
                            };
                            let mut requests = BufReader::new(client_clone);
                            let mut answers = BufReader::new(upstream_clone);
                            let (mut client, mut upstream) = (client, upstream);
                            let (mut req_line, mut resp_line) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                match requests.read_line(&mut req_line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let is_deliver =
                                            req_line.contains(r#""op":"deliver_message""#);
                                        if is_deliver {
                                            {
                                                let (l, cv) = &*reached;
                                                *l.lock().unwrap_or_else(PoisonError::into_inner) =
                                                    true;
                                                cv.notify_all();
                                            }
                                            let (l, cv) = &*release;
                                            let dl = (Instant::now() + Duration::from_secs(3))
                                                .min(outer_deadline);
                                            let mut g =
                                                l.lock().unwrap_or_else(PoisonError::into_inner);
                                            while !*g && !stop_w.load(Ordering::Acquire) {
                                                let now = Instant::now();
                                                if now >= dl {
                                                    break;
                                                }
                                                g = cv
                                                    .wait_timeout(g, dl - now)
                                                    .unwrap_or_else(PoisonError::into_inner)
                                                    .0;
                                            }
                                        }
                                        if upstream.write_all(req_line.as_bytes()).is_err()
                                            || upstream.flush().is_err()
                                        {
                                            break;
                                        }
                                        match answers.read_line(&mut resp_line) {
                                            Ok(0) => break,
                                            Ok(_) => {
                                                if is_deliver {
                                                    finished.store(true, Ordering::Release);
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                        if client.write_all(resp_line.as_bytes()).is_err()
                                            || client.flush().is_err()
                                        {
                                            break;
                                        }
                                        req_line.clear();
                                        resp_line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&proxy_guard.sock)
                .expect("connect cancel proxy client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let call = crate::control::Call::default();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: call.clone(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue Change::Message");

        let hit_proxy = {
            let (l, cv) = &*reached_deliver;
            let dl = Instant::now() + Duration::from_secs(3);
            let mut g = l.lock().unwrap_or_else(PoisonError::into_inner);
            while !*g {
                let now = Instant::now();
                if now >= dl {
                    break;
                }
                g = cv
                    .wait_timeout(g, dl - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            *g
        };
        if cancel_in_flight {
            // Cancel original Call while DeliverMessage is held between preflight and daemon.
            call.test_cancel();
        }
        {
            let (l, cv) = &*release_deliver;
            *l.lock().unwrap_or_else(PoisonError::into_inner) = true;
            cv.notify_all();
        }
        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("reply received");
        let expected = b"\x1b[200~MSG\x1b[201~\r";
        let received = if cancel_in_flight {
            capture.wait_for_len(1, Duration::from_millis(200))
        } else {
            capture.wait_for_len(expected.len(), Duration::from_secs(2))
        };
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();
        let daemon_finished = upstream_finished_deliver.load(Ordering::Acquire);

        drop(queue);
        drop(client);
        proxy_stop.store(true, Ordering::Release);
        let _ = proxy.join();
        real_stop.store(true, Ordering::Release);
        let _ = real_server.join();
        state.shutdown();
        drop(proxy_guard);
        drop(real_guard);

        assert!(hit_proxy, "proxy must have intercepted DeliverMessage");
        assert!(
            daemon_finished,
            "real daemon must have received and finished DeliverMessage (got ans={ans:?}, received_len={})",
            received.len()
        );
        assert_eq!(seq_after, seq_before);
        if cancel_in_flight {
            assert!(
                matches!(
                    ans,
                    crate::deliver::Answer::Not {
                        why: crate::deliver::Why::Gone,
                        ..
                    }
                ) && received.is_empty(),
                "mid-flight cancelled Call must return Why::Gone and send 0 bytes (ans={ans:?}, received_len={})",
                received.len()
            );
        } else {
            assert_eq!(
                ans,
                crate::deliver::Answer::Sent(crate::deliver::Draft::None)
            );
            assert_eq!(received, expected);
        }
    }

    #[test]
    fn answer_from_delivery_reply_preserves_typed_behind_and_stashed_and_safe_control_delivers_once(
    ) {
        use crate::deliver::{Answer, Draft, Why};

        assert_eq!(
            crate::daemon_client::answer_from_delivery_reply(DeliveryReply {
                sent: false,
                stashed: true,
                busy: false,
                draft: None,
                reason: Some("TypedBehind".into()),
            }),
            Answer::Not {
                why: Why::TypedBehind,
                stashed: true,
            }
        );
        assert_eq!(
            crate::daemon_client::answer_from_delivery_reply(DeliveryReply {
                sent: false,
                stashed: false,
                busy: true,
                draft: None,
                reason: Some("delivery lock is busy".into()),
            }),
            Answer::Not {
                why: Why::Slow,
                stashed: false,
            }
        );
        assert_eq!(
            crate::daemon_client::answer_from_delivery_reply(DeliveryReply {
                sent: true,
                stashed: false,
                busy: false,
                draft: Some("restored".into()),
                reason: None,
            }),
            Answer::Sent(Draft::Restored)
        );

        // Positive safe control: matching `met = "claude-code"`, uncancelled Call,
        // no human key -> delivers exact bracketed MSG + Enter once, seq +0.
        let capture = CaptureFile::new("msg-safe-ctrl");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), "msg-safe-ctrl");
        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect safe ctrl client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let met = crate::deliver::Met::default();
        let _ = met.set("claude-code".to_owned());
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met,
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue safe control");
        let ans = reply_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("safe control reply");
        let expected = b"\x1b[200~MSG\x1b[201~\r";
        let received = capture.wait_for_len(expected.len(), Duration::from_secs(2));
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();

        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert_eq!(ans, Answer::Sent(Draft::None));
        assert_eq!(seq_after, seq_before);
        assert_eq!(received, expected);
    }

    #[test]
    fn managed_port_confirm_waits_for_pending_leader_born_backfill_within_window() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        // On Enter, clear the box cleanly WITHOUT emitting OSC 7501 so the
        // controlled hook deterministically injects the fresh root Working
        // report with `leader_born: None`, observes the exact pending snapshot
        // inside the confirm poll loop, and synchronously backfills `records.jobs()`.
        let after = "'\\033[2;1H\\033[K❯ \\033[4;1H\\033[Kworking\\033[2;3H'";
        let (state, info) = spawn_responder_claude_box_in_daemon(after);
        state.apply_asking_snapshot(Some(&[]));
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        let before_job = before.live_job.expect("live_job");
        let pgid = before_job.job_id as i32;
        port.paste_only("hello loop").expect("paste ok");
        assert!(
            port.pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim
        );

        let session = state.get_managed(info.id).expect("session");
        let sess_enter = Arc::clone(&session);
        *session
            .after_enter_submit_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            // Suppress automatic `bring_back` / `drop_gone_jobs` backfill so
            // only the explicit `test_refresh_jobs()` call in the poll hook
            // restores `leader_born`.
            let term = sess_enter.transport.terminal();
            term.set_test_suppress_auto_jobs(true);
            // Simulate OSC 7501 Working arriving with `leader_born: None`
            // (exact `status.rs:637` state before next `records.jobs()` run).
            term.test_apply_osc_status_without_jobs("state=working:app=claude-code", Some(pgid));
        }));

        let observed_pending = Arc::new(AtomicBool::new(false));
        let observed_cb = Arc::clone(&observed_pending);
        let sess_poll = Arc::clone(&session);
        let before_seq = before.report_seq;
        *session
            .on_confirm_poll_snapshot_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move |snap| {
            // Prove the exact first snapshot inside the confirm loop is:
            // same PGID, fresh root Working, and temporarily missing leader_born.
            assert_eq!(snap.job_id, Some(before_job.job_id));
            assert_eq!(snap.job_generation, None);
            assert_eq!(snap.state, Some(crate::terminal::State::Working));
            assert!(snap.report_seq > before_seq);
            observed_cb.store(true, Ordering::Release);
            // Synchronously backfill the real leader_born AFTER this snapshot
            // was captured (no screen lock held here; no sleep race).
            sess_poll.transport.terminal().test_refresh_jobs();
        }));

        let (confirm, seq) = port.confirm_and_submit_enter();
        assert!(
            observed_pending.load(Ordering::Acquire),
            "confirm poll hook must have observed the pending leader_born snapshot"
        );
        assert_eq!(
            confirm,
            EnterConfirm::Confirmed,
            "same-PGID fresh Working with temporarily missing leader_born must wait for backfill within 250ms"
        );
        assert!(seq > before.report_seq);
        let _keys = port.drain_buffered_human_keys();
        state.shutdown();
    }

    #[test]
    fn managed_port_confirm_rejects_different_pgid_and_permanently_missing_birth() {
        use crate::loops::{EnterConfirm, LoopTabPort};

        let after = "'\\033[2;1H\\033[K❯ \\033[4;1H\\033[Kworking\\033[2;3H'";

        // Case A: different PGID with missing birth must stay Unknown.
        {
            let (state, info) = spawn_responder_claude_box_in_daemon(after);
            state.apply_asking_snapshot(Some(&[]));
            let port = state.loop_tab_port(info.id).expect("port");
            let pgid = port.observe().live_job.expect("live_job").job_id as i32;
            port.paste_only("hello loop").expect("paste ok");
            assert!(
                port.pre_enter_observe("hello loop")
                    .pasted_text_matches_verbatim
            );
            let session = state.get_managed(info.id).expect("session");
            let sess_hook = Arc::clone(&session);
            *session
                .after_enter_submit_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
                sess_hook
                    .transport
                    .terminal()
                    .test_apply_osc_status_without_jobs(
                        "state=working:app=claude-code",
                        Some(pgid + 1000),
                    );
            }));
            let (confirm, _) = port.confirm_and_submit_enter();
            assert_eq!(
                confirm,
                EnterConfirm::Unknown,
                "different PGID Working must never confirm"
            );
            let _keys = port.drain_buffered_human_keys();
            state.shutdown();
        }

        // Case B: same PGID with permanently missing leader_born (no backfill) must stay Unknown.
        {
            let (state, info) = spawn_responder_claude_box_in_daemon(after);
            state.apply_asking_snapshot(Some(&[]));
            let port = state.loop_tab_port(info.id).expect("port");
            let before = port.observe();
            let before_job = before.live_job.expect("live_job");
            let pgid = before_job.job_id as i32;
            port.paste_only("hello loop").expect("paste ok");
            assert!(
                port.pre_enter_observe("hello loop")
                    .pasted_text_matches_verbatim
            );
            let session = state.get_managed(info.id).expect("session");
            let sess_hook = Arc::clone(&session);
            *session
                .after_enter_submit_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
                // Suppress automatic `bring_back` / `drop_gone_jobs` backfill on
                // this single synthetic Terminal so `leader_born` stays missing
                // for the entire confirmation window.
                let term = sess_hook.transport.terminal();
                term.set_test_suppress_auto_jobs(true);
                term.test_apply_osc_status_without_jobs(
                    "state=working:app=claude-code",
                    Some(pgid),
                );
            }));
            let poll_count = Arc::new(AtomicU64::new(0));
            let poll_count_cb = Arc::clone(&poll_count);
            *session
                .on_confirm_poll_snapshot_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move |snap| {
                assert_eq!(snap.job_id, Some(before_job.job_id));
                assert_eq!(
                    snap.job_generation, None,
                    "case B must keep leader_born missing on every poll"
                );
                poll_count_cb.fetch_add(1, Ordering::AcqRel);
            }));
            let (confirm, _) = port.confirm_and_submit_enter();
            assert!(
                poll_count.load(Ordering::Acquire) > 0,
                "case B must poll at least once with missing leader_born"
            );
            assert_eq!(
                confirm,
                EnterConfirm::Unknown,
                "permanently missing leader_born must never confirm"
            );
            let _keys = port.drain_buffered_human_keys();
            state.shutdown();
        }

        // Case C: same PGID with a DIFFERENT leader_born generation must stay Unknown.
        {
            let (state, info) = spawn_responder_claude_box_in_daemon(after);
            state.apply_asking_snapshot(Some(&[]));
            let port = state.loop_tab_port(info.id).expect("port");
            let before_job = port.observe().live_job.expect("live_job");
            let pgid = before_job.job_id as i32;
            port.paste_only("hello loop").expect("paste ok");
            assert!(
                port.pre_enter_observe("hello loop")
                    .pasted_text_matches_verbatim
            );
            let session = state.get_managed(info.id).expect("session");
            let sess_hook = Arc::clone(&session);
            *session
                .after_enter_submit_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
                sess_hook
                    .transport
                    .terminal()
                    .test_apply_osc_status_without_jobs(
                        "state=working:app=claude-code",
                        Some(pgid),
                    );
                sess_hook
                    .transport
                    .terminal()
                    .test_set_root_leader_born(before_job.generation.wrapping_add(1));
            }));
            let (confirm, _) = port.confirm_and_submit_enter();
            assert_eq!(
                confirm,
                EnterConfirm::Unknown,
                "same PGID with a different leader_born generation must never confirm"
            );
            let _keys = port.drain_buffered_human_keys();
            state.shutdown();
        }
    }

    #[test]
    fn deliver_message_cancelled_during_read_only_look_before_begin_must_not_send() {
        run_deliver_message_late_cancel_case("msg-late-cancel", true);
    }

    #[test]
    fn deliver_message_with_read_only_look_hook_without_cancel_delivers_once() {
        run_deliver_message_late_cancel_case("msg-late-ok", false);
    }

    fn run_deliver_message_late_cancel_case(label: &str, cancel_at_look: bool) {
        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let session = state.get_managed(info.id).expect("session");
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("{label}-srv"));

        let call = crate::control::Call::default();
        let look_fired = Arc::new(AtomicBool::new(false));
        let look_fired_hook = Arc::clone(&look_fired);
        let call_hook = call.clone();
        *session
            .on_delivery_look_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            look_fired_hook.store(true, Ordering::Release);
            if cancel_at_look {
                // Cancel original Call during daemon's read-only `tab.look()`,
                // before `deliver.rs` / `deliver_agent.rs` reaches its first
                // irreversible `call.begin()`.
                call_hook.test_cancel();
            }
        }));

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect late-cancel client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call,
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue Change::Message");

        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("late-cancel reply");
        let expected = b"\x1b[200~MSG\x1b[201~\r";
        let received = if cancel_at_look {
            capture.wait_for_len(1, Duration::from_millis(200))
        } else {
            capture.wait_for_len(expected.len(), Duration::from_secs(2))
        };
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();

        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert!(
            look_fired.load(Ordering::Acquire),
            "on_delivery_look_hook must have fired inside LockedDeliveryTab::look"
        );
        assert_eq!(seq_after, seq_before);
        if cancel_at_look {
            assert!(
                matches!(
                    ans,
                    crate::deliver::Answer::Not {
                        why: crate::deliver::Why::Gone,
                        ..
                    }
                ) && received.is_empty(),
                "Call cancelled during daemon read-only look() before first begin() must return Why::Gone and send 0 bytes (ans={ans:?}, received_len={})",
                received.len()
            );
        } else {
            assert_eq!(
                ans,
                crate::deliver::Answer::Sent(crate::deliver::Draft::None)
            );
            assert_eq!(received, expected);
        }
    }

    #[test]
    fn deliver_message_client_must_not_send_require_auth_without_explicit_auth_capability() {
        use std::os::unix::fs::DirBuilderExt;

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/rla-{}-{n}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 auth-cap dir");
        let sock_guard = SocketDirGuard {
            sock: dir.join("d.sock"),
            dir,
        };
        let listener = UnixListener::bind(&sock_guard.sock).expect("bind auth-cap mock");
        listener
            .set_nonblocking(true)
            .expect("nonblocking auth-cap mock");

        let saw_require_auth = Arc::new(AtomicBool::new(false));
        let saw_hello_loop_gate = Arc::new(AtomicBool::new(false));
        let saw_auth_srv = Arc::clone(&saw_require_auth);
        let saw_loop_srv = Arc::clone(&saw_hello_loop_gate);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let outer_deadline = Instant::now() + Duration::from_secs(5);
        let srv = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_srv.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let saw_auth_w = Arc::clone(&saw_auth_srv);
                        let saw_loop_w = Arc::clone(&saw_loop_srv);
                        let stop_w = Arc::clone(&stop_srv);
                        workers.push(thread::spawn(move || {
                            let Ok(mut writer) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let trimmed = line.trim_end();
                                        if trimmed.contains(r#""op":"hello""#) {
                                            // Older peer advertising ONLY `supports_atomic_delivery: true`
                                            // without an explicit auth-protocol capability field.
                                            let hello_json = format!(
                                                "{{\"kind\":\"hello\",\"protocol_version\":{DAEMON_PROTOCOL_VERSION},\"daemon_pid\":77,\"uptime_secs\":1,\"session_count\":1,\"supports_atomic_delivery\":true,\"supports_loop_gate\":false}}\n"
                                            );
                                            if let Ok(DaemonResponse::Hello(info)) =
                                                serde_json::from_str::<DaemonResponse>(&hello_json)
                                            {
                                                if info.supports_loop_gate {
                                                    saw_loop_w.store(true, Ordering::Release);
                                                }
                                            }
                                            if writer.write_all(hello_json.as_bytes()).is_err()
                                                || writer.flush().is_err()
                                            {
                                                break;
                                            }
                                        } else if trimmed.contains(r#""op":"deliver_message""#) {
                                            if trimmed.contains(r#""require_auth":true"#) {
                                                saw_auth_w.store(true, Ordering::Release);
                                            }
                                            // Simulate an older peer that ignores `require_auth`
                                            // and replies directly without `DeliveryReady`.
                                            let reply = DaemonResponse::Delivery(DeliveryReply {
                                                sent: true,
                                                stashed: false,
                                                busy: false,
                                                draft: Some("none".into()),
                                                reason: None,
                                            });
                                            if write_json_line(&mut writer, &reply).is_err() {
                                                break;
                                            }
                                        } else if write_json_line(&mut writer, &DaemonResponse::Ok)
                                            .is_err()
                                        {
                                            break;
                                        }
                                        line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect auth-cap client"),
        );
        let remote = crate::daemon_client::DaemonSessionTransport::unread(client, 1, None);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        let _ans = remote.deliver(msg);

        stop.store(true, Ordering::Release);
        drop(remote);
        let _ = srv.join();
        drop(sock_guard);

        assert!(
            !saw_hello_loop_gate.load(Ordering::Acquire),
            "peer without auth capability must keep supports_loop_gate=false"
        );
        assert!(
            !saw_require_auth.load(Ordering::Acquire),
            "client must NOT blindly send require_auth:true to a peer that only advertised supports_atomic_delivery without an explicit auth-protocol capability"
        );
    }

    #[test]
    fn deliver_message_drop_final_reply_after_ready_and_proceed_returns_unknown_without_retry() {
        use std::os::unix::fs::DirBuilderExt;

        let capture = CaptureFile::new("msg-drop-final");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (real_guard, real_stop, real_server) =
            spawn_test_daemon_socket(Arc::clone(&state), "msg-drop-final-real");

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/rlf-{}-{n}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 drop-final proxy dir");
        let proxy_guard = SocketDirGuard {
            sock: dir.join("p.sock"),
            dir,
        };
        let listener = UnixListener::bind(&proxy_guard.sock).expect("bind drop-final proxy");
        listener
            .set_nonblocking(true)
            .expect("nonblocking drop-final proxy");

        let deliver_count = Arc::new(AtomicU64::new(0));
        let saw_ready = Arc::new(AtomicBool::new(false));
        let saw_proceed = Arc::new(AtomicBool::new(false));
        let saw_upstream_sent = Arc::new(AtomicBool::new(false));

        let dc_srv = Arc::clone(&deliver_count);
        let sr_srv = Arc::clone(&saw_ready);
        let sp_srv = Arc::clone(&saw_proceed);
        let ss_srv = Arc::clone(&saw_upstream_sent);
        let proxy_stop = Arc::new(AtomicBool::new(false));
        let proxy_stop_srv = Arc::clone(&proxy_stop);
        let real_sock = real_guard.sock.clone();
        let outer_deadline = Instant::now() + Duration::from_secs(8);

        let proxy = thread::spawn(move || {
            let mut workers = Vec::new();
            while !proxy_stop_srv.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(upstream) = UnixStream::connect(&real_sock) else {
                            continue;
                        };
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(3)));
                        let _ = upstream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = upstream.set_write_timeout(Some(Duration::from_secs(3)));
                        let dc = Arc::clone(&dc_srv);
                        let sr = Arc::clone(&sr_srv);
                        let sp = Arc::clone(&sp_srv);
                        let ss = Arc::clone(&ss_srv);
                        let stop_w = Arc::clone(&proxy_stop_srv);
                        workers.push(thread::spawn(move || {
                            let Ok(client_clone) = client.try_clone() else {
                                return;
                            };
                            let Ok(upstream_clone) = upstream.try_clone() else {
                                return;
                            };
                            let mut requests = BufReader::new(client_clone);
                            let mut answers = BufReader::new(upstream_clone);
                            let (mut client, mut upstream) = (client, upstream);
                            let (mut req_line, mut resp_line) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                match requests.read_line(&mut req_line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let is_deliver =
                                            req_line.contains(r#""op":"deliver_message""#);
                                        if is_deliver {
                                            dc.fetch_add(1, Ordering::AcqRel);
                                        }
                                        if upstream.write_all(req_line.as_bytes()).is_err()
                                            || upstream.flush().is_err()
                                        {
                                            break;
                                        }
                                        match answers.read_line(&mut resp_line) {
                                            Ok(0) => break,
                                            Ok(_) => {
                                                if resp_line.contains(r#""kind":"delivery_ready""#)
                                                {
                                                    sr.store(true, Ordering::Release);
                                                    // Forward DeliveryReady to client.
                                                    if client
                                                        .write_all(resp_line.as_bytes())
                                                        .is_err()
                                                        || client.flush().is_err()
                                                    {
                                                        break;
                                                    }
                                                    // Read client's DeliveryDecision and forward it.
                                                    let mut dec_line = String::new();
                                                    let dec_ok = loop {
                                                        if stop_w.load(Ordering::Acquire)
                                                            || Instant::now() >= outer_deadline
                                                        {
                                                            break false;
                                                        }
                                                        match requests.read_line(&mut dec_line) {
                                                            Ok(0) => break false,
                                                            Ok(_) => break true,
                                                            Err(e)
                                                                if e.kind()
                                                                    == io::ErrorKind::WouldBlock
                                                                    || e.kind()
                                                                        == io::ErrorKind::TimedOut =>
                                                            {
                                                                continue;
                                                            }
                                                            Err(_) => break false,
                                                        }
                                                    };
                                                    if !dec_ok {
                                                        break;
                                                    }
                                                    if dec_line.contains(r#""proceed":true"#) {
                                                        sp.store(true, Ordering::Release);
                                                    }
                                                    if upstream
                                                        .write_all(dec_line.as_bytes())
                                                        .is_err()
                                                        || upstream.flush().is_err()
                                                    {
                                                        break;
                                                    }
                                                    // Read real daemon's final Delivery reply,
                                                    // verify it succeeded, then DROP ONLY it.
                                                    let mut final_line = String::new();
                                                    if let Ok(n) =
                                                        answers.read_line(&mut final_line)
                                                    {
                                                        if n > 0
                                                            && final_line.contains(r#""sent":true"#)
                                                        {
                                                            ss.store(true, Ordering::Release);
                                                        }
                                                    }
                                                    break;
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                        if client.write_all(resp_line.as_bytes()).is_err()
                                            || client.flush().is_err()
                                        {
                                            break;
                                        }
                                        req_line.clear();
                                        resp_line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&proxy_guard.sock)
                .expect("connect drop-final client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue drop-final Change::Message");

        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("drop-final reply");
        let expected = b"\x1b[200~MSG\x1b[201~\r";
        let received = capture.wait_for_len(expected.len(), Duration::from_secs(2));
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();

        drop(queue);
        drop(client);
        proxy_stop.store(true, Ordering::Release);
        let _ = proxy.join();
        real_stop.store(true, Ordering::Release);
        let _ = real_server.join();
        state.shutdown();
        drop(proxy_guard);
        drop(real_guard);

        assert!(
            saw_ready.load(Ordering::Acquire),
            "proxy must have forwarded DeliveryReady"
        );
        assert!(
            saw_proceed.load(Ordering::Acquire),
            "proxy must have forwarded DeliveryDecision(proceed: true)"
        );
        assert!(
            saw_upstream_sent.load(Ordering::Acquire),
            "real daemon must have completed paste+Enter with sent: true"
        );
        assert_eq!(
            deliver_count.load(Ordering::Acquire),
            1,
            "DeliverMessage MUST NOT be retried after final reply is dropped"
        );
        assert!(
            matches!(
                ans,
                crate::deliver::Answer::Not {
                    why: crate::deliver::Why::Unknown,
                    stashed: false
                }
            ),
            "dropped final reply after Ready+Proceed must return Why::Unknown (got {ans:?})"
        );
        assert_eq!(received, expected, "PTY must receive exact MSG+CR once");
        assert_eq!(seq_after, seq_before);
    }

    #[test]
    fn window_change_message_refuses_mixed_atomic_true_auth_false() {
        run_window_cap_matrix_case("cap-t-f", true, false);
    }

    #[test]
    fn window_change_message_refuses_mixed_atomic_false_auth_true() {
        run_window_cap_matrix_case("cap-f-t", false, true);
    }

    #[test]
    fn window_change_message_legacy_false_false_delivers_via_write_user() {
        run_window_cap_matrix_case("cap-f-f", false, false);
    }

    #[test]
    fn window_change_message_atomic_true_auth_true_delivers_once() {
        run_window_cap_matrix_case("cap-t-t", true, true);
    }

    fn run_window_cap_matrix_case(label: &str, atomic: bool, auth: bool) {
        use std::os::unix::fs::DirBuilderExt;

        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (real_guard, real_stop, real_server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("{label}-real"));

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let proxy_guard = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = PathBuf::from(format!("/tmp/rlw-{}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => Some(SocketDirGuard {
                        sock: dir.join("p.sock"),
                        dir,
                    }),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 cap-matrix proxy dir: {e}"),
                }
            })
            .expect("allocate unique 0700 cap-matrix proxy dir within 64 attempts");
        let listener = UnixListener::bind(&proxy_guard.sock).expect("bind cap-matrix proxy");
        listener
            .set_nonblocking(true)
            .expect("nonblocking cap-matrix proxy");

        let deliver_count = Arc::new(AtomicU64::new(0));
        let write_user_count = Arc::new(AtomicU64::new(0));
        let dc_srv = Arc::clone(&deliver_count);
        let wu_srv = Arc::clone(&write_user_count);
        let proxy_stop = Arc::new(AtomicBool::new(false));
        let proxy_stop_srv = Arc::clone(&proxy_stop);
        let real_sock = real_guard.sock.clone();
        let outer_deadline = Instant::now() + Duration::from_secs(8);

        let proxy = thread::spawn(move || {
            let mut workers = Vec::new();
            while !proxy_stop_srv.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(upstream) = UnixStream::connect(&real_sock) else {
                            continue;
                        };
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(3)));
                        let _ = upstream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = upstream.set_write_timeout(Some(Duration::from_secs(3)));
                        let dc = Arc::clone(&dc_srv);
                        let wu = Arc::clone(&wu_srv);
                        let stop_w = Arc::clone(&proxy_stop_srv);
                        workers.push(thread::spawn(move || {
                            let Ok(client_clone) = client.try_clone() else {
                                return;
                            };
                            let Ok(upstream_clone) = upstream.try_clone() else {
                                return;
                            };
                            let mut requests = BufReader::new(client_clone);
                            let mut answers = BufReader::new(upstream_clone);
                            let (mut client, mut upstream) = (client, upstream);
                            let (mut req_line, mut resp_line) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                match requests.read_line(&mut req_line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let is_hello = req_line.contains(r#""op":"hello""#);
                                        if req_line.contains(r#""op":"deliver_message""#) {
                                            dc.fetch_add(1, Ordering::AcqRel);
                                        }
                                        if req_line.contains(r#""op":"write_user""#) {
                                            wu.fetch_add(1, Ordering::AcqRel);
                                        }
                                        if upstream.write_all(req_line.as_bytes()).is_err()
                                            || upstream.flush().is_err()
                                        {
                                            break;
                                        }
                                        match answers.read_line(&mut resp_line) {
                                            Ok(0) => break,
                                            Ok(_) => {
                                                if is_hello {
                                                    resp_line = resp_line
                                                        .replace(
                                                            r#""supports_atomic_delivery":true"#,
                                                            &format!(
                                                                r#""supports_atomic_delivery":{atomic}"#
                                                            ),
                                                        )
                                                        .replace(
                                                            r#""supports_delivery_auth":true"#,
                                                            &format!(
                                                                r#""supports_delivery_auth":{auth}"#
                                                            ),
                                                        );
                                                }
                                                if resp_line.contains(r#""kind":"delivery_ready""#)
                                                {
                                                    if client
                                                        .write_all(resp_line.as_bytes())
                                                        .is_err()
                                                        || client.flush().is_err()
                                                    {
                                                        break;
                                                    }
                                                    let mut dec_line = String::new();
                                                    let dec_ok = loop {
                                                        if stop_w.load(Ordering::Acquire)
                                                            || Instant::now() >= outer_deadline
                                                        {
                                                            break false;
                                                        }
                                                        match requests.read_line(&mut dec_line) {
                                                            Ok(0) => break false,
                                                            Ok(_) => break true,
                                                            Err(e)
                                                                if e.kind()
                                                                    == io::ErrorKind::WouldBlock
                                                                    || e.kind()
                                                                        == io::ErrorKind::TimedOut =>
                                                            {
                                                                continue;
                                                            }
                                                            Err(_) => break false,
                                                        }
                                                    };
                                                    if !dec_ok
                                                        || upstream
                                                            .write_all(dec_line.as_bytes())
                                                            .is_err()
                                                        || upstream.flush().is_err()
                                                    {
                                                        break;
                                                    }
                                                    resp_line.clear();
                                                    match answers.read_line(&mut resp_line) {
                                                        Ok(0) | Err(_) => break,
                                                        Ok(_) => {}
                                                    }
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                        if client.write_all(resp_line.as_bytes()).is_err()
                                            || client.flush().is_err()
                                        {
                                            break;
                                        }
                                        req_line.clear();
                                        resp_line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&proxy_guard.sock)
                .expect("connect cap-matrix client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue cap-matrix Change::Message");

        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("cap-matrix reply");
        let expected = b"\x1b[200~MSG\x1b[201~\r";
        let received = if atomic == auth {
            capture.wait_for_len(expected.len(), Duration::from_secs(2))
        } else {
            capture.wait_for_len(1, Duration::from_millis(200))
        };
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();
        let dc = deliver_count.load(Ordering::Acquire);
        let wu = write_user_count.load(Ordering::Acquire);

        drop(queue);
        drop(client);
        proxy_stop.store(true, Ordering::Release);
        let _ = proxy.join();
        real_stop.store(true, Ordering::Release);
        let _ = real_server.join();
        state.shutdown();
        drop(proxy_guard);
        drop(real_guard);

        match (atomic, auth) {
            (true, true) => {
                assert_eq!(dc, 1, "true+true must send exactly one DeliverMessage");
                assert_eq!(wu, 0, "true+true must not use human WriteUser");
                assert_eq!(seq_after, seq_before);
                assert_eq!(
                    ans,
                    crate::deliver::Answer::Sent(crate::deliver::Draft::None)
                );
                assert_eq!(received, expected);
            }
            (false, false) => {
                assert_eq!(dc, 0, "legacy false+false must not send DeliverMessage");
                assert!(
                    wu >= 1,
                    "legacy false+false must deliver via legacy WriteUser"
                );
                assert_eq!(
                    ans,
                    crate::deliver::Answer::Sent(crate::deliver::Draft::None)
                );
                assert_eq!(received, expected);
            }
            _ => {
                assert_eq!(
                    dc, 0,
                    "mixed capability ({atomic}, {auth}) must send 0 DeliverMessage (got dc={dc}, wu={wu}, ans={ans:?})"
                );
                assert_eq!(
                    wu, 0,
                    "mixed capability ({atomic}, {auth}) must send 0 WriteUser (got dc={dc}, wu={wu}, ans={ans:?})"
                );
                assert!(
                    matches!(ans, crate::deliver::Answer::Not { .. }),
                    "mixed capability ({atomic}, {auth}) must refuse safely (got {ans:?})"
                );
                assert!(
                    received.is_empty(),
                    "mixed capability ({atomic}, {auth}) must deliver 0 bytes"
                );
                assert_eq!(seq_after, seq_before);
            }
        }
    }

    #[test]
    fn daemon_dispatch_rejects_deliver_message_with_require_auth_false() {
        run_daemon_dispatch_no_auth_case("explicit-false", r#","require_auth":false"#);
    }

    #[test]
    fn daemon_dispatch_rejects_deliver_message_with_require_auth_omitted() {
        run_daemon_dispatch_no_auth_case("omitted-field", "");
    }

    fn run_daemon_dispatch_no_auth_case(label: &str, auth_json: &str) {
        let capture = CaptureFile::new(&format!("no-auth-{label}"));
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("no-auth-{label}"));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();

        let mut stream = UnixStream::connect(&sock_guard.sock).expect("connect raw uds");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let raw = format!(
            "{{\"op\":\"deliver_message\",\"id\":{},\"text\":\"MSG\",\"paste\":false,\"whom\":\"anyone\"{auth_json}}}\n",
            info.id
        );
        stream.write_all(raw.as_bytes()).expect("write raw request");
        stream.flush().expect("flush raw request");

        let mut resp_line = String::new();
        let bytes_read = BufReader::new(stream)
            .read_line(&mut resp_line)
            .expect("read daemon response");
        assert!(
            bytes_read > 0,
            "raw UDS request ({label}) must reach daemon and receive a response"
        );
        let received = capture.wait_for_len(1, Duration::from_millis(200));
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();

        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        let resp: DaemonResponse =
            serde_json::from_str(resp_line.trim()).expect("parse daemon response");
        let refused = matches!(
            resp,
            DaemonResponse::Error { .. }
                | DaemonResponse::Delivery(DeliveryReply { sent: false, .. })
        );
        assert!(
            refused,
            "daemon dispatch must reject DeliverMessage when require_auth is {label} (got {resp:?})"
        );
        assert!(
            received.is_empty(),
            "daemon dispatch must send 0 bytes/0 Enter when require_auth is {label} (got {} bytes)",
            received.len()
        );
        assert_eq!(
            seq_after, seq_before,
            "daemon dispatch must not bump user_input_seq when require_auth is {label}"
        );
    }

    #[test]
    fn deliver_message_answer_round_trips_not_reported_program_and_stashed() {
        use crate::deliver::{Answer, Why};
        use crate::Program;

        for program in [Program::Claude, Program::Codex, Program::Agy] {
            for stashed in [false, true] {
                let why = Why::NotReported(program);
                let reply = DeliveryReply {
                    sent: false,
                    stashed,
                    busy: false,
                    draft: None,
                    reason: Some(format!("{why:?}")),
                };
                assert_eq!(
                    crate::daemon_client::answer_from_delivery_reply(reply),
                    Answer::Not { why, stashed },
                    "DeliveryReply must round-trip {why:?} (stashed={stashed}) without collapsing to NoAnswer"
                );
            }
        }
    }

    #[test]
    fn deliver_message_human_key_during_preflight_to_proceed_must_not_send_and_keeps_key() {
        run_deliver_message_human_key_race_case("msg-key-race", true);
    }

    #[test]
    fn deliver_message_same_path_without_human_key_control_delivers_once() {
        run_deliver_message_human_key_race_case("msg-key-ctrl", false);
    }

    fn run_deliver_message_human_key_race_case(label: &str, inject_human_key: bool) {
        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let session = state.get_managed(info.id).expect("session");
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("{label}-srv"));

        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let state_cb = Arc::clone(&state);
        let id = info.id;
        *session
            .on_delivery_look_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            hook_fired_cb.store(true, Ordering::Release);
            if inject_human_key {
                // Real human keystroke arriving after daemon's initial `tab.look()`
                // snapshot (`before`) and before `DeliveryDecision { proceed: true }`.
                // Bumps `user_input_seq` and buffers `b"h"` under the delivery lock.
                let resp = state_cb.test_dispatch_write_user(id, b"h");
                assert!(
                    matches!(resp, DaemonResponse::Ok),
                    "buffered human WriteUser must be accepted (got {resp:?})"
                );
            }
        }));

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect key-race client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let wire_status_before = client
            .program_status(info.id)
            .expect("status before")
            .user_input_seq;
        let wire_session_before = client
            .status()
            .expect("daemon status before")
            .sessions
            .into_iter()
            .find(|s| s.id == info.id)
            .expect("session before")
            .user_input_seq;
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            // Real arrival time (NOT faked `now - 1s`).
            came: Instant::now(),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue key-race Change::Message");

        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("key-race reply");
        let expected_ctrl = b"\x1b[200~MSG\x1b[201~\r";
        let received = if inject_human_key {
            capture.wait_for_len(1, Duration::from_secs(2))
        } else {
            capture.wait_for_len(expected_ctrl.len(), Duration::from_secs(2))
        };
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();
        let wire_status_after = client
            .program_status(info.id)
            .expect("status after")
            .user_input_seq;
        let wire_session_after = client
            .status()
            .expect("daemon status after")
            .sessions
            .into_iter()
            .find(|s| s.id == info.id)
            .expect("session after")
            .user_input_seq;

        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert!(
            hook_fired.load(Ordering::Acquire),
            "on_delivery_look_hook must have fired inside LockedDeliveryTab::look"
        );
        if inject_human_key {
            assert_eq!(
                seq_after,
                seq_before + 1,
                "injected human key must be counted exactly once"
            );
            assert!(
                matches!(ans, crate::deliver::Answer::Not { .. }),
                "human key arriving during preflight->Proceed must block programmatic delivery (got {ans:?})"
            );
            assert_eq!(
                received, b"h",
                "PTY must receive ONLY the real human key b\"h\" with 0 programmatic paste/Enter"
            );
        } else {
            assert_eq!(seq_after, seq_before);
            assert_eq!(
                ans,
                crate::deliver::Answer::Sent(crate::deliver::Draft::None)
            );
            assert_eq!(received, expected_ctrl);
            assert_eq!(
                wire_status_after,
                wire_status_before + 2,
                "ProgramStatusReply.user_input_seq must advance +2 on authorized Change::Message (before={wire_status_before}, after={wire_status_after})"
            );
            assert_eq!(
                wire_session_after,
                wire_session_before + 2,
                "SessionInfo.user_input_seq from status() must advance +2 on authorized Change::Message (before={wire_session_before}, after={wire_session_after})"
            );
        }
    }

    #[test]
    fn deliver_message_refuses_when_same_app_switches_job_generation_during_look() {
        use crate::loops::LoopTabPort;

        let capture = CaptureFile::new("msg-job-gen");
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let session = state.get_managed(info.id).expect("session");
        let port = state.loop_tab_port(info.id).expect("port");
        let before_job = port.observe().live_job.expect("live_job");
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), "msg-job-gen-srv");

        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let sess_cb = Arc::clone(&session);
        *session
            .on_delivery_look_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            // Switch ONLY `leader_born` (same app "claude-code", same PGID,
            // no OS PID probing) while `on_delivery_look_hook` runs.
            let term = sess_cb.transport.terminal();
            term.set_test_suppress_auto_jobs(true);
            term.test_set_root_leader_born(before_job.generation.wrapping_add(1));
            hook_fired_cb.store(true, Ordering::Release);
        }));

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect job-gen client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = crate::deliver::Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: crate::deliver::For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue job-gen Change::Message");

        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("job-gen reply");
        let received = capture.wait_for_len(1, Duration::from_millis(200));
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();

        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert!(
            hook_fired.load(Ordering::Acquire),
            "on_delivery_look_hook must have switched job generation"
        );
        assert_eq!(seq_after, seq_before);
        assert!(
            matches!(ans, crate::deliver::Answer::Not { .. }),
            "same-app job generation switch during look must refuse delivery (got {ans:?})"
        );
        assert!(
            received.is_empty(),
            "same-app job generation switch must write 0 bytes and 0 Enter (got {} bytes)",
            received.len()
        );
    }

    #[test]
    fn try_now_half_written_blocks_non_claude_agent_but_allows_plain_shell() {
        use crate::deliver::{Answer, Direct, For, Message, Why};
        use crate::loops::LoopTabPort;

        // 1. Non-Claude agent (`app=codex`, not at prompt) with `half_written=true`
        //    must be blocked with `Why::HalfWritten` and 0 bytes written.
        {
            let capture = CaptureFile::new("half-codex");
            let state = Arc::new(DaemonState::new());
            let info = spawn_empty_msg_capture_box(&state, &capture);
            let session = state.get_managed(info.id).expect("session");
            let port = state.loop_tab_port(info.id).expect("port");
            let pgid = port.observe().live_job.expect("live_job").job_id as i32;
            session
                .transport
                .terminal()
                .test_apply_osc_status("state=idle:app=codex", Some(pgid));

            let mut tab = Direct {
                to: session.transport.as_ref(),
                half_written: true,
            };
            let msg = Message {
                text: "MSG".into(),
                paste: false,
                call: Default::default(),
                came: Instant::now(),
                whom: For::Anyone,
                met: Default::default(),
            };
            let ans = crate::deliver::try_now(&mut tab, &msg);
            let received = capture.wait_for_len(1, Duration::from_millis(200));
            state.shutdown();

            assert_eq!(
                ans,
                Answer::Not {
                    why: Why::HalfWritten,
                    stashed: false,
                },
                "non-Claude agent with half_written=true must return Why::HalfWritten"
            );
            assert!(
                received.is_empty(),
                "half-written agent refusal must write 0 bytes"
            );
        }

        // 2. Plain shell (no OSC app, `For::Anyone`) with `half_written=true`
        //    must still follow `as_before` and deliver exact `MSG\r`.
        {
            let capture = CaptureFile::new("half-shell");
            let ready = CaptureFile::new("half-shell-ready");
            let state = Arc::new(DaemonState::new());
            let mut opts = SpawnOptions::new("/bin/sh", "/");
            let cap_path = capture.path.to_string_lossy().into_owned();
            let ready_path = ready.path.to_string_lossy().into_owned();
            opts.args = vec![
                OsString::from("-c"),
                OsString::from(
                    "stty -echo -icanon -isig -icrnl min 0 time 20 && printf R > \"$2\" && exec /bin/cat >> \"$1\" || exit 1",
                ),
                OsString::from("sh"),
                OsString::from(cap_path),
                OsString::from(ready_path),
            ];
            let shell_info = state
                .spawn_session(SpawnSessionRequest {
                    workspace: "w".into(),
                    binding: Default::default(),
                    options: WireSpawnOptions::from(&opts),
                    fallback: false,
                    asked: None,
                })
                .expect("spawn plain shell");
            assert_eq!(
                ready.wait_for_len(1, Duration::from_secs(2)),
                b"R",
                "plain shell fixture must finish stty -icrnl before input is sent"
            );
            let shell_session = state.get_managed(shell_info.id).expect("shell session");
            let mut tab = Direct {
                to: shell_session.transport.as_ref(),
                half_written: true,
            };
            let msg = Message {
                text: "MSG".into(),
                paste: false,
                call: Default::default(),
                came: Instant::now(),
                whom: For::Anyone,
                met: Default::default(),
            };
            let ans = crate::deliver::try_now(&mut tab, &msg);
            let received = capture.wait_for_len(4, Duration::from_secs(2));
            state.shutdown();

            assert_eq!(ans, Answer::Sent(crate::deliver::Draft::None));
            assert_eq!(
                received, b"MSG\r",
                "plain shell with half_written=true must still deliver exact MSG+CR via as_before (got {received:?})"
            );
        }
    }

    #[test]
    fn window_change_message_half_written_blocks_agent_but_allows_plain_shell() {
        use crate::deliver::{Answer, Draft, For, Message, Why};
        use crate::loops::LoopTabPort;

        // 1. Agent (`app=codex`, not at prompt) with real `user_half_written == true`
        //    must return `Why::HalfWritten` and write 0 programmatic bytes over Queue -> UDS.
        {
            let capture = CaptureFile::new("q-half-codex");
            let state = Arc::new(DaemonState::new());
            let info = spawn_empty_msg_capture_box(&state, &capture);
            let session = state.get_managed(info.id).expect("session");
            let port = state.loop_tab_port(info.id).expect("port");
            let pgid = port.observe().live_job.expect("live_job").job_id as i32;
            session
                .transport
                .terminal()
                .test_apply_osc_status("state=idle:app=codex", Some(pgid));
            let (sock_guard, stop, server) =
                spawn_test_daemon_socket(Arc::clone(&state), "q-half-codex-srv");
            let client = Arc::new(
                crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                    .expect("connect q-half-codex client"),
            );
            let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
            // Real non-Enter human key through this exact Queue establishes
            // both window `Queue::half_written` and server `user_half_written`.
            queue
                .put(crate::tab_input::Change::Write(b"x".to_vec()))
                .expect("enqueue q-half-codex Change::Write");
            assert!(
                queue.flush(Instant::now() + Duration::from_secs(2)),
                "q-half-codex Write must flush within 2s"
            );
            assert!(
                queue.half_written(),
                "fixture must establish real Queue::half_written=true"
            );
            assert!(
                session.transport.user_half_written(),
                "fixture must establish real user_half_written=true"
            );
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            let msg = Message {
                text: "MSG".into(),
                paste: false,
                call: Default::default(),
                came: Instant::now(),
                whom: For::Anyone,
                met: Default::default(),
            };
            queue
                .put(crate::tab_input::Change::Message {
                    message: msg,
                    reply: reply_tx,
                })
                .expect("enqueue q-half-codex Change::Message");
            let ans = reply_rx
                .recv_timeout(Duration::from_secs(4))
                .expect("q-half-codex reply");
            let received = capture.wait_for_len(2, Duration::from_millis(200));

            drop(queue);
            drop(client);
            stop.store(true, Ordering::Release);
            let _ = server.join();
            state.shutdown();
            drop(sock_guard);

            assert_eq!(
                ans,
                Answer::Not {
                    why: Why::HalfWritten,
                    stashed: false,
                },
                "Queue Change::Message to non-Claude agent with half_written=true must return Why::HalfWritten (got {ans:?})"
            );
            assert!(
                !received.windows(3).any(|w| w == b"MSG") && !received.contains(&b'\r'),
                "refused half-written agent delivery must write 0 MSG/Enter bytes (got {received:?})"
            );
        }

        // 2. Plain shell (`app=None`, fake `/bin/cat` stdin — never executes commands)
        //    with real `user_half_written == true` and `For::Anyone` must still deliver exact `xMSG\r`.
        {
            let capture = CaptureFile::new("q-half-shell");
            let ready = CaptureFile::new("q-half-shell-ready");
            let state = Arc::new(DaemonState::new());
            let mut opts = SpawnOptions::new("/bin/sh", "/");
            let cap_path = capture.path.to_string_lossy().into_owned();
            let ready_path = ready.path.to_string_lossy().into_owned();
            opts.args = vec![
                OsString::from("-c"),
                OsString::from(
                    "stty -echo -icanon -isig -icrnl min 0 time 20 && printf R > \"$2\" && exec /bin/cat >> \"$1\" || exit 1",
                ),
                OsString::from("sh"),
                OsString::from(cap_path),
                OsString::from(ready_path),
            ];
            let shell_info = state
                .spawn_session(SpawnSessionRequest {
                    workspace: "w".into(),
                    binding: Default::default(),
                    options: WireSpawnOptions::from(&opts),
                    fallback: false,
                    asked: None,
                })
                .expect("spawn plain shell for Queue");
            assert_eq!(
                ready.wait_for_len(1, Duration::from_secs(2)),
                b"R",
                "queue plain shell fixture must finish stty -icrnl before input is sent"
            );
            let shell_session = state.get_managed(shell_info.id).expect("shell session");
            let (sock_guard, stop, server) =
                spawn_test_daemon_socket(Arc::clone(&state), "q-half-shell-srv");
            let client = Arc::new(
                crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                    .expect("connect q-half-shell client"),
            );
            let queue =
                crate::tab_input::Queue::new(&client, shell_info.id, Arc::new(NoopTabHeard));
            // Real non-Enter human key through this exact Queue establishes
            // both window `Queue::half_written` and server `user_half_written`.
            queue
                .put(crate::tab_input::Change::Write(b"x".to_vec()))
                .expect("enqueue q-half-shell Change::Write");
            assert!(
                queue.flush(Instant::now() + Duration::from_secs(2)),
                "q-half-shell Write must flush within 2s"
            );
            assert!(
                queue.half_written(),
                "shell fixture must establish real Queue::half_written=true"
            );
            assert!(
                shell_session.transport.user_half_written(),
                "shell fixture must establish real user_half_written=true"
            );
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            let msg = Message {
                text: "MSG".into(),
                paste: false,
                call: Default::default(),
                came: Instant::now(),
                whom: For::Anyone,
                met: Default::default(),
            };
            queue
                .put(crate::tab_input::Change::Message {
                    message: msg,
                    reply: reply_tx,
                })
                .expect("enqueue q-half-shell Change::Message");
            let ans = reply_rx
                .recv_timeout(Duration::from_secs(4))
                .expect("q-half-shell reply");
            let received = capture.wait_for_len(5, Duration::from_secs(2));

            drop(queue);
            drop(client);
            stop.store(true, Ordering::Release);
            let _ = server.join();
            state.shutdown();
            drop(sock_guard);

            assert_eq!(ans, Answer::Sent(Draft::None));
            assert_eq!(
                received, b"xMSG\r",
                "Queue Change::Message to plain shell with half_written=true must still deliver exact xMSG+CR (got {received:?})"
            );
        }
    }

    #[derive(Clone, Copy)]
    enum BarrierPoint {
        BeforeDeliverForward,
        BeforeReadyForward,
    }

    #[test]
    fn window_preflight_to_lock_human_key_must_not_send_and_keeps_key() {
        run_window_barrier_proxy_case("wb-key", BarrierPoint::BeforeDeliverForward, Some(true));
    }

    #[test]
    fn window_preflight_to_lock_without_human_key_control_delivers_once() {
        run_window_barrier_proxy_case("wb-key-ctrl", BarrierPoint::BeforeDeliverForward, None);
    }

    #[test]
    fn window_delivery_ready_permission_wait_before_proceed_must_not_send() {
        run_window_barrier_proxy_case("wb-blocked", BarrierPoint::BeforeReadyForward, Some(false));
    }

    #[test]
    fn window_delivery_ready_without_state_change_control_delivers_once() {
        run_window_barrier_proxy_case("wb-blocked-ctrl", BarrierPoint::BeforeReadyForward, None);
    }

    fn run_window_barrier_proxy_case(
        label: &str,
        point: BarrierPoint,
        mutate_human_key: Option<bool>,
    ) {
        use crate::deliver::{Answer, Draft, For, Message};
        use crate::loops::LoopTabPort;
        use std::os::unix::fs::DirBuilderExt;

        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let session = state.get_managed(info.id).expect("session");
        let port = state.loop_tab_port(info.id).expect("port");
        let pgid = port.observe().live_job.expect("live_job").job_id as i32;
        let (real_guard, real_stop, real_server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("{label}-real"));

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let proxy_guard = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = PathBuf::from(format!("/tmp/rlb-{}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => Some(SocketDirGuard {
                        sock: dir.join("p.sock"),
                        dir,
                    }),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 barrier proxy dir: {e}"),
                }
            })
            .expect("allocate unique 0700 barrier proxy dir within 64 attempts");
        let listener = UnixListener::bind(&proxy_guard.sock).expect("bind barrier proxy");
        listener
            .set_nonblocking(true)
            .expect("nonblocking barrier proxy");

        let reached = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let reached_srv = Arc::clone(&reached);
        let release_srv = Arc::clone(&release);
        let proxy_stop = Arc::new(AtomicBool::new(false));
        let proxy_stop_srv = Arc::clone(&proxy_stop);
        let real_sock = real_guard.sock.clone();
        let outer_deadline = Instant::now() + Duration::from_secs(8);

        let wait_release = move |stop_w: &AtomicBool, rel: &(Mutex<bool>, Condvar)| {
            let dl = (Instant::now() + Duration::from_secs(3)).min(outer_deadline);
            let mut g = rel.0.lock().unwrap_or_else(PoisonError::into_inner);
            while !*g && !stop_w.load(Ordering::Acquire) {
                let now = Instant::now();
                if now >= dl {
                    break;
                }
                g = rel
                    .1
                    .wait_timeout(g, dl - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        };

        let proxy = thread::spawn(move || {
            let mut workers = Vec::new();
            while !proxy_stop_srv.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(upstream) = UnixStream::connect(&real_sock) else {
                            continue;
                        };
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(3)));
                        let _ = upstream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = upstream.set_write_timeout(Some(Duration::from_secs(3)));
                        let reached_w = Arc::clone(&reached_srv);
                        let release_w = Arc::clone(&release_srv);
                        let stop_w = Arc::clone(&proxy_stop_srv);
                        workers.push(thread::spawn(move || {
                            let Ok(client_clone) = client.try_clone() else {
                                return;
                            };
                            let Ok(upstream_clone) = upstream.try_clone() else {
                                return;
                            };
                            let mut requests = BufReader::new(client_clone);
                            let mut answers = BufReader::new(upstream_clone);
                            let (mut client, mut upstream) = (client, upstream);
                            let (mut req_line, mut resp_line) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                match requests.read_line(&mut req_line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let is_deliver =
                                            req_line.contains(r#""op":"deliver_message""#);
                                        if matches!(point, BarrierPoint::BeforeDeliverForward)
                                            && is_deliver
                                        {
                                            *reached_w
                                                .0
                                                .lock()
                                                .unwrap_or_else(PoisonError::into_inner) = true;
                                            reached_w.1.notify_all();
                                            wait_release(&stop_w, &release_w);
                                        }
                                        if upstream.write_all(req_line.as_bytes()).is_err()
                                            || upstream.flush().is_err()
                                        {
                                            break;
                                        }
                                        match answers.read_line(&mut resp_line) {
                                            Ok(0) => break,
                                            Ok(_) => {
                                                if resp_line.contains(r#""kind":"delivery_ready""#)
                                                {
                                                    if matches!(
                                                        point,
                                                        BarrierPoint::BeforeReadyForward
                                                    ) {
                                                        *reached_w.0.lock().unwrap_or_else(
                                                            PoisonError::into_inner,
                                                        ) = true;
                                                        reached_w.1.notify_all();
                                                        wait_release(&stop_w, &release_w);
                                                    }
                                                    if client
                                                        .write_all(resp_line.as_bytes())
                                                        .is_err()
                                                        || client.flush().is_err()
                                                    {
                                                        break;
                                                    }
                                                    let mut dec_line = String::new();
                                                    let dec_ok = loop {
                                                        if stop_w.load(Ordering::Acquire)
                                                            || Instant::now() >= outer_deadline
                                                        {
                                                            break false;
                                                        }
                                                        match requests.read_line(&mut dec_line) {
                                                            Ok(0) => break false,
                                                            Ok(_) => break true,
                                                            Err(e)
                                                                if e.kind()
                                                                    == io::ErrorKind::WouldBlock
                                                                    || e.kind()
                                                                        == io::ErrorKind::TimedOut =>
                                                            {
                                                                continue;
                                                            }
                                                            Err(_) => break false,
                                                        }
                                                    };
                                                    if !dec_ok
                                                        || upstream
                                                            .write_all(dec_line.as_bytes())
                                                            .is_err()
                                                        || upstream.flush().is_err()
                                                    {
                                                        break;
                                                    }
                                                    resp_line.clear();
                                                    match answers.read_line(&mut resp_line) {
                                                        Ok(0) | Err(_) => break,
                                                        Ok(_) => {}
                                                    }
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                        if client.write_all(resp_line.as_bytes()).is_err()
                                            || client.flush().is_err()
                                        {
                                            break;
                                        }
                                        req_line.clear();
                                        resp_line.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&proxy_guard.sock)
                .expect("connect barrier client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue barrier Change::Message");

        let hit_barrier = {
            let dl = Instant::now() + Duration::from_secs(3);
            let mut g = reached.0.lock().unwrap_or_else(PoisonError::into_inner);
            while !*g {
                let now = Instant::now();
                if now >= dl {
                    break;
                }
                g = reached
                    .1
                    .wait_timeout(g, dl - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            *g
        };

        if let Some(send_key) = mutate_human_key {
            if send_key {
                assert!(matches!(
                    state.test_dispatch_write_user(info.id, b"x"),
                    DaemonResponse::Ok
                ));
            } else {
                session
                    .transport
                    .terminal()
                    .test_apply_osc_status("state=blocked:app=claude-code", Some(pgid));
            }
        }
        {
            *release.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
            release.1.notify_all();
        }

        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("barrier reply");
        let expected_ctrl = b"\x1b[200~MSG\x1b[201~\r";
        let received = match mutate_human_key {
            Some(true) => capture.wait_for_len(1, Duration::from_secs(2)),
            Some(false) => capture.wait_for_len(1, Duration::from_millis(200)),
            None => capture.wait_for_len(expected_ctrl.len(), Duration::from_secs(2)),
        };
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();

        drop(queue);
        drop(client);
        proxy_stop.store(true, Ordering::Release);
        let _ = proxy.join();
        real_stop.store(true, Ordering::Release);
        let _ = real_server.join();
        state.shutdown();
        drop(proxy_guard);
        drop(real_guard);

        assert!(hit_barrier, "proxy must have reached barrier point");
        match mutate_human_key {
            Some(true) => {
                assert_eq!(seq_after, seq_before + 1);
                assert!(
                    matches!(ans, Answer::Not { .. }),
                    "human key between window look and daemon lock must refuse delivery (got {ans:?})"
                );
                assert_eq!(
                    received, b"x",
                    "PTY must receive ONLY human key b\"x\" with 0 programmatic bytes"
                );
            }
            Some(false) => {
                assert_eq!(seq_after, seq_before);
                assert!(
                    matches!(ans, Answer::Not { .. }),
                    "permission wait (Blocked) arriving before Proceed must refuse delivery (got {ans:?})"
                );
                assert!(
                    received.is_empty(),
                    "permission wait before Proceed must send 0 paste and 0 Enter (got {received:?})"
                );
            }
            None => {
                assert_eq!(seq_after, seq_before);
                assert_eq!(ans, Answer::Sent(Draft::None));
                assert_eq!(received, expected_ctrl);
            }
        }
    }

    #[test]
    fn deliver_message_post_paste_job_generation_switch_must_not_send_enter() {
        run_post_paste_switch_case("pp-gen", true);
    }

    #[test]
    fn deliver_message_post_paste_without_switch_control_delivers_once() {
        run_post_paste_switch_case("pp-gen-ctrl", false);
    }

    fn run_post_paste_switch_case(label: &str, switch_gen: bool) {
        use crate::deliver::{Answer, Draft, For, Message};
        use crate::loops::LoopTabPort;

        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let session = state.get_managed(info.id).expect("session");
        let port = state.loop_tab_port(info.id).expect("port");
        let before_job = port.observe().live_job.expect("live_job");
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("{label}-srv"));

        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let sess_cb = Arc::clone(&session);
        *session
            .on_after_delivery_paste_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            hook_fired_cb.store(true, Ordering::Release);
            if switch_gen {
                let term = sess_cb.transport.terminal();
                term.set_test_suppress_auto_jobs(true);
                term.test_set_root_leader_born(before_job.generation.wrapping_add(1));
            }
        }));

        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect post-paste client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let msg = Message {
            text: "MSG".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: For::Anyone,
            met: Default::default(),
        };
        queue
            .put(crate::tab_input::Change::Message {
                message: msg,
                reply: reply_tx,
            })
            .expect("enqueue post-paste Change::Message");

        let ans = reply_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("post-paste reply");
        let expected_ctrl = b"\x1b[200~MSG\x1b[201~\r";
        let received = capture.wait_for_len(expected_ctrl.len(), Duration::from_millis(500));
        let seq_after = state.get_transport(info.id).expect("t").user_input_seq();

        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        assert!(
            hook_fired.load(Ordering::Acquire),
            "on_after_delivery_paste_hook must have fired after paste"
        );
        assert_eq!(seq_after, seq_before);
        if switch_gen {
            assert!(
                matches!(ans, Answer::Not { .. }),
                "job generation switch between paste and Enter must refuse conservatively (got {ans:?})"
            );
            assert!(
                !received.contains(&b'\r'),
                "job generation switch between paste and Enter must send 0 Enter (got {received:?})"
            );
        } else {
            assert_eq!(ans, Answer::Sent(Draft::None));
            assert_eq!(received, expected_ctrl);
        }
    }

    #[test]
    fn window_change_checked_while_loop_holds_lock_must_not_buffer_as_human_key() {
        run_change_checked_lock_case("chk-held", true);
    }

    #[test]
    fn window_change_checked_after_lock_released_delivers_once() {
        run_change_checked_lock_case("chk-free", false);
    }

    fn run_change_checked_lock_case(label: &str, hold_lock: bool) {
        let capture = CaptureFile::new(label);
        let state = Arc::new(DaemonState::new());
        let info = spawn_empty_msg_capture_box(&state, &capture);
        let (sock_guard, stop, server) =
            spawn_test_daemon_socket(Arc::clone(&state), &format!("{label}-srv"));

        let guard = if hold_lock {
            Some(
                state
                    .try_acquire_loop_delivery_lock(info.id)
                    .expect("acquire loop delivery lock"),
            )
        } else {
            None
        };
        let seq_before = state.get_transport(info.id).expect("t").user_input_seq();
        let client = Arc::new(
            crate::daemon_client::DaemonClient::connect_any_version(&sock_guard.sock)
                .expect("connect checked client"),
        );
        let queue = crate::tab_input::Queue::new(&client, info.id, Arc::new(NoopTabHeard));
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        queue
            .put(crate::tab_input::Change::Checked {
                bytes: 3,
                make: Box::new(|_| vec![(Duration::ZERO, b"CHK".to_vec())]),
                done: Box::new(move |ok| {
                    let _ = done_tx.send(ok);
                }),
            })
            .expect("enqueue Change::Checked");
        let done_ok = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Change::Checked done callback");
        let seq_before_unlock = state.get_transport(info.id).expect("t").user_input_seq();
        drop(guard);

        let received = if hold_lock {
            capture.wait_for_len(1, Duration::from_millis(200))
        } else {
            capture.wait_for_len(3, Duration::from_secs(2))
        };

        drop(queue);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        state.shutdown();
        drop(sock_guard);

        if hold_lock {
            assert!(
                !done_ok,
                "programmatic Change::Checked must NOT report success while loop holds delivery lock"
            );
            assert_eq!(
                seq_before_unlock, seq_before,
                "programmatic Change::Checked must NOT be miscounted as human user_input_seq"
            );
            assert!(
                received.is_empty(),
                "programmatic Change::Checked must NOT be buffered and replayed on unlock (got {received:?})"
            );
        } else {
            assert!(done_ok, "Change::Checked with free lock must succeed");
            assert_eq!(
                received, b"CHK",
                "Change::Checked with free lock must deliver exact bytes once (got {received:?})"
            );
        }
    }

    #[test]
    fn daemon_hello_keeps_loop_gate_false_until_scheduler_exists() {
        let state = Arc::new(DaemonState::new());
        assert!(
            !state.hello_info().supports_loop_gate,
            "daemon must keep supports_loop_gate=false until the real loop scheduler is wired"
        );
        state.shutdown();
    }

    fn alloc_private_loop_store_dir(label: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::DirBuilderExt;

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rls-{}-{label}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 loop store dir: {e}"),
                }
            })
            .expect("allocate unique 0700 loop store dir");
        let store_path = dir.join("loops.json");
        (dir, store_path)
    }

    #[test]
    fn daemon_restart_with_in_flight_in_file_store_recovers_pending_review_without_resend() {
        use crate::loops::{
            AttemptOutcome, AttemptSource, CallerContext, DaemonLoopDriver, FileLoopStore,
            LoopBinding, LoopEngine, LoopError, LoopStore, LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("inflight");
        let store = Arc::new(FileLoopStore::new(&store_path));

        // First daemon run: persist a real `InFlight` attempt via `begin_delivery`.
        let (loop_id, binding) = {
            let (state, info, _init_obs) = spawn_empty_claude_tui_in_daemon();
            state.apply_asking_snapshot(Some(&[]));
            state.set_loop_conversation_producer(
                info.id,
                Some(Arc::new(|_job| Some("conv-sched-1".to_owned()))),
            );
            let port = state.loop_tab_port(info.id).expect("port");
            let obs = port.observe();
            let binding = LoopBinding {
                channel: obs.channel.clone(),
                profile: obs.profile.clone(),
                tab_id: obs.tab_id.clone(),
                conversation_id: "conv-sched-1".to_owned(),
            };
            let caller = CallerContext {
                channel: obs.channel.clone(),
                profile: obs.profile.clone(),
                verified: true,
            };
            let mut engine = LoopEngine::new();
            let rec = engine
                .add(
                    &caller,
                    NewLoopSpec {
                        binding: binding.clone(),
                        label: "inflight-restart".to_owned(),
                        prompt: "hello loop".to_owned(),
                        interval_ms: 60_000,
                    },
                    0,
                )
                .expect("add 1m loop");
            let _ticket = engine
                .begin_delivery(
                    &rec.id,
                    AttemptSource::Scheduled,
                    &obs,
                    60_000,
                    store.as_ref(),
                )
                .expect("persist InFlight");
            state.shutdown();
            (rec.id, binding)
        };

        // Restart into a brand-new daemon and recover from disk FileLoopStore.
        let loaded = store.load().expect("load loops.json");
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(loaded.snapshot)
            .expect("recover_after_restart");
        let rec = recovered.get(&loop_id).expect("recovered record");
        assert!(
            rec.pending_review,
            "recovered InFlight loop must enter pending_review"
        );
        assert!(
            rec.attempts
                .iter()
                .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash),
            "recovered InFlight attempt must become UnknownAfterCrash"
        );
        assert!(
            !recovered.tab_holds().is_empty(),
            "recovered InFlight loop must persist a tab-level hold"
        );

        let (state2, info2, before2) = spawn_empty_claude_tui_in_daemon();
        state2.apply_asking_snapshot(Some(&[]));
        state2.set_loop_conversation_producer(
            info2.id,
            Some(Arc::new(move |_job| Some(binding.conversation_id.clone()))),
        );
        let port2 = state2.loop_tab_port(info2.id).expect("port2");
        let mut driver2 = DaemonLoopDriver::new(recovered, store);
        let err = driver2
            .deliver_due_once(&loop_id, AttemptSource::Restart, 120_000, &port2)
            .expect_err("pending_review loop must refuse automatic resend");
        assert!(
            matches!(err, LoopError::PendingReview),
            "expected LoopError::PendingReview (got {err:?})"
        );
        assert!(
            !port2
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "recovered InFlight loop must send 0 paste"
        );
        assert_eq!(
            port2.observe().report_seq,
            before2.report_seq,
            "recovered InFlight loop must send 0 Enter"
        );
        state2.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn daemon_restart_with_delivered_loop_and_old_done_does_not_redeliver() {
        use crate::loops::{
            AttemptOutcome, AttemptSource, CallerContext, DaemonLoopDriver, FileLoopStore,
            GateDecision, LoopBinding, LoopEngine, LoopStore, LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("delivered");
        let store = Arc::new(FileLoopStore::new(&store_path));

        let (state, info, _init_obs) = spawn_empty_claude_tui_in_daemon();
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-sched-2".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let obs = port.observe();
        let mut engine = LoopEngine::new();
        let caller = CallerContext {
            channel: obs.channel.clone(),
            profile: obs.profile.clone(),
            verified: true,
        };
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs.channel.clone(),
                        profile: obs.profile.clone(),
                        tab_id: obs.tab_id.clone(),
                        conversation_id: "conv-sched-2".to_owned(),
                    },
                    label: "delivered-barrier".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add 1m loop");
        let loop_id = rec.id;

        let driver_store: Arc<dyn LoopStore> = store.clone();
        let mut driver = DaemonLoopDriver::new(engine, driver_store);
        let run = driver
            .deliver_due_once(&loop_id, AttemptSource::Scheduled, 60_000, &port)
            .expect("deliver once");
        assert!(run.outcome.sent_enter, "first due delivery must send Enter");
        assert_eq!(run.outcome.attempt.outcome, AttemptOutcome::Delivered);

        // Reload persisted snapshot from disk and verify `Delivered` + old Done barrier.
        let loaded = store.load().expect("load persisted loops.json");
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(loaded.snapshot)
            .expect("recover delivered snapshot");
        let persisted = recovered.get(&loop_id).expect("persisted loop");
        assert!(
            persisted
                .attempts
                .iter()
                .any(|a| a.outcome == AttemptOutcome::Delivered),
            "disk FileLoopStore must record AttemptOutcome::Delivered"
        );
        let decision = recovered
            .evaluate_gate(&loop_id, &obs)
            .expect("evaluate gate against old Done");
        assert!(
            matches!(decision, GateDecision::Wait { .. }),
            "old Done report_seq must NOT allow redelivery (got {decision:?})"
        );
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);
    }

    struct FakeLoopClock {
        now_ms: AtomicU64,
    }

    impl FakeLoopClock {
        fn new(initial_ms: u64) -> Self {
            Self {
                now_ms: AtomicU64::new(initial_ms),
            }
        }

        fn set_ms(&self, ms: u64) {
            self.now_ms.store(ms, Ordering::Release);
        }
    }

    impl crate::loops::LoopClock for FakeLoopClock {
        fn now_ms(&self) -> u64 {
            self.now_ms.load(Ordering::Acquire)
        }
    }

    #[test]
    fn daemon_scheduler_waits_until_due_then_delivers_once_across_skipped_intervals_and_persists() {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-clk");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, _init_obs) = spawn_empty_claude_tui_in_daemon();
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-sched-clk-1".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut seed_engine = LoopEngine::new();
        let rec = seed_engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-sched-clk-1".to_owned(),
                    },
                    label: "clk-1m".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed 1m loop");
        let loop_id = rec.id;
        store
            .save(&seed_engine.snapshot())
            .expect("persist seeded 1m loop");

        assert!(
            !state.hello_info().supports_loop_gate,
            "supports_loop_gate must be false before scheduler attaches"
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert_eq!(
            handle.loop_count(),
            1,
            "scheduler must complete initial load/registration of seeded loop"
        );
        assert!(
            state.hello_info().supports_loop_gate,
            "supports_loop_gate must flip true once scheduler is attached"
        );

        // Before due time: zero paste, zero Enter.
        clock.set_ms(59_999);
        handle.wake();
        let not_due_deadline = Instant::now() + Duration::from_millis(120);
        while Instant::now() < not_due_deadline {
            if port.observe().report_seq > before.report_seq {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !port
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "not-due loop must send 0 paste"
        );
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "not-due loop must send 0 Enter"
        );

        // Jump fake clock past multiple 1-minute intervals (5m = 300_000ms).
        clock.set_ms(300_000);
        handle.wake();
        let due_deadline = Instant::now() + Duration::from_secs(2);
        let delivered_count = loop {
            let loaded = store.load().expect("reload loops.json");
            let count = loaded
                .snapshot
                .records
                .iter()
                .find(|r| r.id == loop_id)
                .map_or(0, |r| {
                    r.attempts
                        .iter()
                        .filter(|a| a.outcome == AttemptOutcome::Delivered)
                        .count()
                });
            if count > 0 || Instant::now() >= due_deadline {
                break count;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            delivered_count, 1,
            "skipping multiple intervals must deliver exactly once and persist Delivered"
        );
        assert!(
            port.observe().report_seq > before.report_seq,
            "delivered loop must advance report_seq with one Enter"
        );

        // Advance further with old Done report_seq still unchanged: must NOT redeliver.
        clock.set_ms(600_000);
        handle.wake();
        let old_done_deadline = Instant::now() + Duration::from_millis(120);
        while Instant::now() < old_done_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let reloaded = store.load().expect("reload after old Done");
        let after_count = reloaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        assert_eq!(
            after_count, 1,
            "old Done report_seq must never trigger a second Delivered attempt"
        );

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn daemon_scheduler_empty_or_all_paused_has_zero_extra_wakes_and_joins_cleanly() {
        use crate::loops::{
            CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore, LoopTabPort,
            NewLoopSpec,
        };

        // Part A: empty store -> zero spurious wake-ups.
        {
            let (dir, store_path) = alloc_private_loop_store_dir("sched-empty");
            let store = Arc::new(FileLoopStore::new(&store_path));
            let state = Arc::new(DaemonState::new());
            let clock = Arc::new(FakeLoopClock::new(0));
            let sched_store: Arc<dyn LoopStore> = store;
            let handle = state.attach_loop_scheduler(sched_store, clock);
            assert_eq!(handle.loop_count(), 0);
            let w0 = handle.wake_count();
            thread::sleep(Duration::from_millis(100));
            assert_eq!(
                handle.wake_count(),
                w0,
                "empty store must produce zero extra scheduler wake-ups"
            );
            handle.stop_and_join();
            state.shutdown();
            let _ = fs::remove_file(&store_path);
            let _ = fs::remove_dir(&dir);
        }

        // Part B: all loops paused -> zero spurious wake-ups and 0 writes even past due.
        {
            let (dir, store_path) = alloc_private_loop_store_dir("sched-paused");
            let store = Arc::new(FileLoopStore::new(&store_path));
            let (state, info, before) = spawn_empty_claude_tui_in_daemon();
            state.apply_asking_snapshot(Some(&[]));
            state.set_loop_conversation_producer(
                info.id,
                Some(Arc::new(|_job| Some("conv-sched-paused".to_owned()))),
            );
            let port = state.loop_tab_port(info.id).expect("port");
            let caller = CallerContext {
                channel: before.channel.clone(),
                profile: before.profile.clone(),
                verified: true,
            };
            let mut seed = LoopEngine::new();
            let rec = seed
                .add(
                    &caller,
                    NewLoopSpec {
                        binding: LoopBinding {
                            channel: before.channel.clone(),
                            profile: before.profile.clone(),
                            tab_id: before.tab_id.clone(),
                            conversation_id: "conv-sched-paused".to_owned(),
                        },
                        label: "paused-1m".to_owned(),
                        prompt: "hello loop".to_owned(),
                        interval_ms: 60_000,
                    },
                    0,
                )
                .expect("seed paused loop");
            seed.pause(&rec.id).expect("pause seeded loop");
            store.save(&seed.snapshot()).expect("persist paused loop");

            let clock = Arc::new(FakeLoopClock::new(120_000));
            let sched_store: Arc<dyn LoopStore> = store;
            let handle = state.attach_loop_scheduler(sched_store, clock);
            assert_eq!(handle.loop_count(), 1);
            let w1 = handle.wake_count();
            thread::sleep(Duration::from_millis(100));
            assert_eq!(
                handle.wake_count(),
                w1,
                "all-paused store must produce zero extra scheduler wake-ups"
            );
            assert!(
                !port
                    .pre_enter_observe("hello loop")
                    .pasted_text_matches_verbatim,
                "paused loop must send 0 paste"
            );
            assert_eq!(
                port.observe().report_seq,
                before.report_seq,
                "paused loop must send 0 Enter"
            );
            handle.stop_and_join();
            state.shutdown();
            let _ = fs::remove_file(&store_path);
            let _ = fs::remove_dir(&dir);
        }
    }

    #[test]
    fn daemon_scheduler_never_resends_persisted_in_flight_loop_on_startup() {
        use crate::loops::{
            AttemptOutcome, AttemptSource, CallerContext, FileLoopStore, LoopBinding, LoopEngine,
            LoopStore, LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-inflight");
        let store = Arc::new(FileLoopStore::new(&store_path));

        // Seed a real `InFlight` attempt on disk from a prior daemon run.
        let (loop_id, conv_id) = {
            let (state, info, _init_obs) = spawn_empty_claude_tui_in_daemon();
            state.apply_asking_snapshot(Some(&[]));
            let conv = "conv-sched-inflight".to_owned();
            let conv_cb = conv.clone();
            state.set_loop_conversation_producer(
                info.id,
                Some(Arc::new(move |_job| Some(conv_cb.clone()))),
            );
            let port = state.loop_tab_port(info.id).expect("port");
            let obs = port.observe();
            let caller = CallerContext {
                channel: obs.channel.clone(),
                profile: obs.profile.clone(),
                verified: true,
            };
            let mut seed = LoopEngine::new();
            let rec = seed
                .add(
                    &caller,
                    NewLoopSpec {
                        binding: LoopBinding {
                            channel: obs.channel.clone(),
                            profile: obs.profile.clone(),
                            tab_id: obs.tab_id.clone(),
                            conversation_id: conv.clone(),
                        },
                        label: "inflight-sched".to_owned(),
                        prompt: "hello loop".to_owned(),
                        interval_ms: 60_000,
                    },
                    0,
                )
                .expect("seed inflight loop");
            let _ticket = seed
                .begin_delivery(
                    &rec.id,
                    AttemptSource::Scheduled,
                    &obs,
                    60_000,
                    store.as_ref(),
                )
                .expect("persist InFlight");
            state.shutdown();
            (rec.id, conv)
        };

        // Restart into a new daemon and attach the real scheduler past due time.
        let (state2, info2, before2) = spawn_empty_claude_tui_in_daemon();
        state2.apply_asking_snapshot(Some(&[]));
        let conv_cb2 = conv_id;
        state2.set_loop_conversation_producer(
            info2.id,
            Some(Arc::new(move |_job| Some(conv_cb2.clone()))),
        );
        let port2 = state2.loop_tab_port(info2.id).expect("port2");
        let clock = Arc::new(FakeLoopClock::new(300_000));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state2.attach_loop_scheduler(sched_store, clock);
        assert_eq!(handle.loop_count(), 1);

        let deadline = Instant::now() + Duration::from_secs(2);
        let recovered_unknown = loop {
            let loaded = store.load().expect("reload inflight store");
            let found = loaded
                .snapshot
                .records
                .iter()
                .find(|r| r.id == loop_id)
                .is_some_and(|r| {
                    r.pending_review
                        && r.attempts
                            .iter()
                            .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
                });
            if found || Instant::now() >= deadline {
                break found;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            recovered_unknown,
            "scheduler startup must recover persisted InFlight as pending_review + UnknownAfterCrash"
        );
        assert!(
            !port2
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "recovered InFlight loop must send 0 paste"
        );
        assert_eq!(
            port2.observe().report_seq,
            before2.report_seq,
            "recovered InFlight loop must send 0 Enter"
        );
        handle.stop_and_join();
        state2.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn daemon_scheduler_duplicate_attach_drop_must_not_stop_first_worker() {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-dup");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, _init_obs) = spawn_empty_claude_tui_in_daemon();
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-sched-dup".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let obs = port.observe();
        let caller = CallerContext {
            channel: obs.channel.clone(),
            profile: obs.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs.channel.clone(),
                        profile: obs.profile.clone(),
                        tab_id: obs.tab_id.clone(),
                        conversation_id: "conv-sched-dup".to_owned(),
                    },
                    label: "dup-attach".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed loop");
        let loop_id = rec.id;
        store.save(&seed.snapshot()).expect("persist seeded loop");

        let clock = Arc::new(FakeLoopClock::new(0));
        let store_1: Arc<dyn LoopStore> = store.clone();
        let store_2: Arc<dyn LoopStore> = store.clone();
        let handle1 = state.attach_loop_scheduler(store_1, clock.clone());
        let handle2 = state.attach_loop_scheduler(store_2, clock.clone());
        // Dropping the duplicate handle must NOT stop the first owned worker.
        drop(handle2);

        clock.set_ms(120_000);
        handle1.wake();
        let deadline = Instant::now() + Duration::from_secs(2);
        let delivered = loop {
            let loaded = store.load().expect("reload dup store");
            let found = loaded
                .snapshot
                .records
                .iter()
                .find(|r| r.id == loop_id)
                .is_some_and(|r| {
                    r.attempts
                        .iter()
                        .any(|a| a.outcome == AttemptOutcome::Delivered)
                });
            if found || Instant::now() >= deadline {
                break found;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let still_ready = state.hello_info().supports_loop_gate;

        handle1.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            still_ready,
            "dropping a duplicate LoopSchedulerHandle must keep first worker ready"
        );
        assert!(
            delivered,
            "dropping a duplicate LoopSchedulerHandle must NOT stop the first worker from delivering"
        );
    }

    struct CountingLoopStore {
        inner: Arc<crate::loops::FileLoopStore>,
        load_count: AtomicU64,
        save_count: AtomicU64,
        fail_save: AtomicBool,
        hold_first_load: Option<Arc<(Mutex<bool>, Condvar)>>,
    }

    impl crate::loops::LoopStore for CountingLoopStore {
        fn save(
            &self,
            snapshot: &crate::loops::LoopSnapshot,
        ) -> Result<(), crate::loops::LoopError> {
            self.save_count.fetch_add(1, Ordering::AcqRel);
            if self.fail_save.load(Ordering::Acquire) {
                return Err(crate::loops::LoopError::StoreFailed(
                    "injected startup save failure".into(),
                ));
            }
            self.inner.save(snapshot)
        }

        fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
            let n = self.load_count.fetch_add(1, Ordering::AcqRel);
            if n == 0 {
                if let Some(ref gate) = self.hold_first_load {
                    let dl = Instant::now() + Duration::from_millis(200);
                    let mut released = gate.0.lock().unwrap_or_else(PoisonError::into_inner);
                    while !*released {
                        let now = Instant::now();
                        if now >= dl {
                            break;
                        }
                        released = gate
                            .1
                            .wait_timeout(released, dl - now)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0;
                    }
                }
            }
            self.inner.load()
        }
    }

    #[test]
    fn daemon_scheduler_concurrent_attach_only_first_touches_store() {
        use crate::loops::LoopStore;

        let (dir, store_path) = alloc_private_loop_store_dir("sched-race");
        let file_store = Arc::new(crate::loops::FileLoopStore::new(&store_path));
        file_store
            .save(&crate::loops::LoopSnapshot::default())
            .expect("seed empty snapshot");
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let counting = Arc::new(CountingLoopStore {
            inner: file_store,
            load_count: AtomicU64::new(0),
            save_count: AtomicU64::new(0),
            fail_save: AtomicBool::new(false),
            hold_first_load: Some(Arc::clone(&gate)),
        });
        let store_trait: Arc<dyn LoopStore> = counting.clone();
        let state = Arc::new(DaemonState::new());
        let clock = Arc::new(FakeLoopClock::new(0));

        // First caller claims slot and pauses briefly inside `store.load()`.
        let s1 = Arc::clone(&state);
        let st1 = Arc::clone(&store_trait);
        let c1 = clock.clone();
        let t1 = thread::spawn(move || s1.attach_loop_scheduler(st1, c1));

        let wait_first = Instant::now() + Duration::from_secs(1);
        while counting.load_count.load(Ordering::Acquire) == 0 && Instant::now() < wait_first {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(counting.load_count.load(Ordering::Acquire) >= 1);

        // Second caller enters concurrently while first is still inside `store.load()`.
        let s2 = Arc::clone(&state);
        let st2 = Arc::clone(&store_trait);
        let c2 = clock.clone();
        let h2 = s2.attach_loop_scheduler(st2, c2);

        // Release first caller immediately and join it.
        *gate.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        gate.1.notify_all();
        let h1 = t1.join().expect("attach 1");
        let loads = counting.load_count.load(Ordering::Acquire);
        drop(h2);
        drop(h1);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            loads, 1,
            "scheduler slot must be claimed BEFORE load/save so concurrent attach only loads once (got {loads})"
        );
    }

    #[test]
    fn daemon_scheduler_startup_save_failure_stays_not_ready_and_sends_zero_bytes() {
        use crate::loops::{
            AttemptSource, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-savefail");
        let file_store = Arc::new(FileLoopStore::new(&store_path));

        // Seed a real persisted `InFlight` attempt so startup recovery must save.
        let conv_id = "conv-sched-savefail".to_owned();
        {
            let (state, info, _init_obs) = spawn_empty_claude_tui_in_daemon();
            state.apply_asking_snapshot(Some(&[]));
            let conv_cb = conv_id.clone();
            state.set_loop_conversation_producer(
                info.id,
                Some(Arc::new(move |_job| Some(conv_cb.clone()))),
            );
            let port = state.loop_tab_port(info.id).expect("port");
            let obs = port.observe();
            let caller = CallerContext {
                channel: obs.channel.clone(),
                profile: obs.profile.clone(),
                verified: true,
            };
            let mut seed = LoopEngine::new();
            let rec = seed
                .add(
                    &caller,
                    NewLoopSpec {
                        binding: LoopBinding {
                            channel: obs.channel.clone(),
                            profile: obs.profile.clone(),
                            tab_id: obs.tab_id.clone(),
                            conversation_id: conv_id.clone(),
                        },
                        label: "save-fail".to_owned(),
                        prompt: "hello loop".to_owned(),
                        interval_ms: 60_000,
                    },
                    0,
                )
                .expect("seed loop");
            let _ticket = seed
                .begin_delivery(
                    &rec.id,
                    AttemptSource::Scheduled,
                    &obs,
                    60_000,
                    file_store.as_ref(),
                )
                .expect("persist InFlight");
            state.shutdown();
        }

        let counting = Arc::new(CountingLoopStore {
            inner: file_store,
            load_count: AtomicU64::new(0),
            save_count: AtomicU64::new(0),
            fail_save: AtomicBool::new(true),
            hold_first_load: None,
        });
        let (state2, info2, before2) = spawn_empty_claude_tui_in_daemon();
        state2.apply_asking_snapshot(Some(&[]));
        let conv_cb2 = conv_id;
        state2.set_loop_conversation_producer(
            info2.id,
            Some(Arc::new(move |_job| Some(conv_cb2.clone()))),
        );
        let port2 = state2.loop_tab_port(info2.id).expect("port2");
        let clock = Arc::new(FakeLoopClock::new(300_000));
        let sched_store: Arc<dyn LoopStore> = counting.clone();
        let handle = state2.attach_loop_scheduler(sched_store, clock);

        assert!(
            !state2.hello_info().supports_loop_gate,
            "failed startup recovery save must NOT mark supports_loop_gate ready"
        );
        assert!(
            counting.save_count.load(Ordering::Acquire) >= 1,
            "startup recovery must have attempted to save recovered InFlight state"
        );
        assert!(
            !port2
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "failed startup save must send 0 paste"
        );
        assert_eq!(
            port2.observe().report_seq,
            before2.report_seq,
            "failed startup save must send 0 Enter"
        );

        handle.stop_and_join();
        state2.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn daemon_scheduler_due_loop_with_missing_tab_does_not_spin_at_1ms() {
        use crate::loops::{
            CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-missing");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let channel = crate::instance_name().to_owned();
        let caller = CallerContext {
            channel: channel.clone(),
            profile: "default".to_owned(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let _rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel,
                        profile: "default".to_owned(),
                        tab_id: "tab-not-present-yet".to_owned(),
                        conversation_id: "conv-missing-tab".to_owned(),
                    },
                    label: "missing-tab".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed missing-tab loop");
        store.save(&seed.snapshot()).expect("persist missing-tab");

        let state = Arc::new(DaemonState::new());
        let clock = Arc::new(FakeLoopClock::new(120_000));
        let sched_store: Arc<dyn LoopStore> = store;
        let handle = state.attach_loop_scheduler(sched_store, clock);
        assert_eq!(handle.loop_count(), 1);
        let w0 = handle.wake_count();
        thread::sleep(Duration::from_millis(100));
        let delta = handle.wake_count().saturating_sub(w0);

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            delta < 10,
            "due loop whose tab is temporarily missing must NOT spin at 1ms (woke {delta} times in 100ms)"
        );
    }

    #[test]
    fn daemon_scheduler_on_tick_stop_without_delivery_persists_to_store() {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-stop-persist");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.apply_asking_snapshot(Some(&[]));
        // Live conversation intentionally differs from binding -> on_tick returns Stop.
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-different".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-expected".to_owned(),
                    },
                    label: "stop-persist".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed mismatch loop");
        let loop_id = rec.id;
        store.save(&seed.snapshot()).expect("persist mismatch loop");

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        clock.set_ms(120_000);
        handle.wake();

        let deadline = Instant::now() + Duration::from_secs(2);
        let persisted_stopped = loop {
            let loaded = store.load().expect("reload stop-persist store");
            let found = loaded
                .snapshot
                .records
                .iter()
                .find(|r| r.id == loop_id)
                .is_some_and(|r| {
                    r.paused_individual
                        && r.attempts
                            .iter()
                            .any(|a| a.outcome == AttemptOutcome::Stopped)
                });
            if found || Instant::now() >= deadline {
                break found;
            }
            thread::sleep(Duration::from_millis(10));
        };

        handle.stop_and_join();
        assert!(
            !port
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "stopped loop must send 0 paste"
        );
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "stopped loop must send 0 Enter"
        );
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            persisted_stopped,
            "on_tick Stop without delivery must persist paused_individual + Stopped to FileLoopStore"
        );
    }

    fn spawn_two_round_claude_tui_in_daemon(
        state: &Arc<DaemonState>,
        capture: &CaptureFile,
        done_trigger: &CaptureFile,
        done_emitted: &CaptureFile,
    ) -> (SessionInfo, crate::loops::TabObservation) {
        use crate::loops::{BoxState, LoopTabPort};

        let edge = "─".repeat(80);
        // Independent foreground group, handles up to 2 exact rounds of:
        //   22-byte `\x1b[200~hello loop\x1b[201~` -> echo `❯ hello loop`
        //   1-byte `0x0d` Enter -> clear box + emit ONE real root Working OSC
        // After round 1, waits (bounded 2s) for private trigger file "$2" to be
        // non-empty before emitting ONE real root Done OSC over PTY stdout and
        // writing marker `E` to "$3" so the test can distinguish output vs parse
        // vs scheduler notification/delivery. Every stdin byte is logged via
        // `tee -a "$1"` (never executed).
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || exit 1; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             round=0; \
             while [ \"$round\" -lt 2 ]; do \
               got=$(dd bs=1 count=22 2>/dev/null | tee -a \"$1\" | od -An -tx1 | tr -d '[:space:]'); \
               if [ \"$got\" != '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then break; fi; \
               printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
               enter=$(dd bs=1 count=1 2>/dev/null | tee -a \"$1\" | od -An -tx1 | tr -d '[:space:]'); \
               if [ \"$enter\" != '0d' ]; then break; fi; \
               printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[4;1H\\033[Kworking\\033[2;3H'; \
               round=$((round + 1)); \
               if [ \"$round\" -eq 1 ]; then \
                 tries=0; \
                 while [ ! -s \"$2\" ] && [ \"$tries\" -lt 200 ]; do \
                   sleep 0.01; \
                   tries=$((tries + 1)); \
                 done; \
                 if [ ! -s \"$2\" ]; then break; fi; \
                 printf '\\033]7501;state=done:app=claude-code\\007\\033[4;1H\\033[Kready\\033[2;3H'; \
                 printf E > \"$3\"; \
               fi; \
             done; \
             stty -echo -icanon -isig -icrnl min 1 time 0; \
             exec /bin/cat >> \"$1\""
        );
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-2r-fg \"$2\" \"$3\" \"$4\"",
            "rusterm-2r-shell",
            &inner,
            capture.path.to_str().expect("utf8 path"),
            done_trigger.path.to_str().expect("utf8 trigger path"),
            done_emitted.path.to_str().expect("utf8 marker path"),
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn two-round claude tui");
        let port = state.loop_tab_port(info.id).expect("port");
        let deadline = Instant::now() + Duration::from_secs(2);
        let obs = loop {
            let o = port.observe();
            if matches!(o.box_state, BoxState::Empty)
                && o.status == Some(crate::loops::AgentStatus::Done)
                && o.live_job.is_some()
            {
                break o;
            }
            assert!(
                Instant::now() < deadline,
                "two-round synthetic TUI did not reach Empty+Done+live_job within 2s"
            );
            thread::sleep(Duration::from_millis(10));
        };
        (info, obs)
    }

    #[test]
    fn daemon_scheduler_delivers_second_round_only_after_new_working_done() {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-2r");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let capture = CaptureFile::new("sched-2r-cap");
        let done_trigger = CaptureFile::new("sched-2r-done");
        let done_emitted = CaptureFile::new("sched-2r-marker");
        let state = Arc::new(DaemonState::new());
        let (info, obs) =
            spawn_two_round_claude_tui_in_daemon(&state, &capture, &done_trigger, &done_emitted);
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-sched-2r".to_owned()))),
        );
        let before_job = obs.live_job.expect("live_job");
        let port = state.loop_tab_port(info.id).expect("port");

        let caller = CallerContext {
            channel: obs.channel.clone(),
            profile: obs.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs.channel.clone(),
                        profile: obs.profile.clone(),
                        tab_id: obs.tab_id.clone(),
                        conversation_id: "conv-sched-2r".to_owned(),
                    },
                    label: "two-round".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed two-round loop");
        let loop_id = rec.id;
        store.save(&seed.snapshot()).expect("persist two-round");

        let count_delivered = || {
            store
                .load()
                .expect("reload 2r store")
                .snapshot
                .records
                .iter()
                .find(|r| r.id == loop_id)
                .map_or(0, |r| {
                    r.attempts
                        .iter()
                        .filter(|a| a.outcome == AttemptOutcome::Delivered)
                        .count()
                })
        };

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());

        // Round 1 due.
        clock.set_ms(60_000);
        handle.wake();
        let dl1 = Instant::now() + Duration::from_secs(2);
        while count_delivered() < 1 && Instant::now() < dl1 {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(count_delivered(), 1, "round 1 must deliver exactly once");

        // Wait until worker is parked after round 1 and verify real Working report.
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "scheduler must park after round 1 delivery"
        );
        let working_obs = crate::loops::LoopTabPort::observe(&port);
        assert_eq!(working_obs.live_job, Some(before_job));
        assert_eq!(
            working_obs.status,
            Some(crate::loops::AgentStatus::Working),
            "round 1 Enter must have produced a single real Working report"
        );
        assert!(
            working_obs.report_seq > obs.report_seq,
            "round 1 Working report_seq must strictly exceed initial Done report_seq"
        );

        // At 120_000 the loop is overdue, but NO new Done has arrived yet -> must NOT send.
        let w_stale = handle.wake_count();
        clock.set_ms(120_000);
        handle.wake();
        let dl_stale = Instant::now() + Duration::from_secs(2);
        while handle.wake_count() == w_stale && Instant::now() < dl_stale {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            handle.wake_count() > w_stale,
            "scheduler must actually wake and inspect overdue state at 120_000"
        );
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "scheduler must re-park after overdue inspection without new Done"
        );
        assert_eq!(
            count_delivered(),
            1,
            "scheduler must NOT redeliver before a new Working -> Done turn completes"
        );

        // Signal the fake TUI child to emit ONE REAL OSC 7501 Done report over
        // PTY stdout on the SAME `(pgid, gen)` while already overdue at 120_000.
        // Per docs/loops.md:108-110, the scheduler should catch up ONCE immediately
        // without waiting until 180_000.
        let w_done = handle.wake_count();
        fs::write(&done_trigger.path, b"D").expect("signal fake TUI to emit fresh Done OSC");
        assert_eq!(
            done_emitted.wait_for_len(1, Duration::from_secs(2)),
            b"E",
            "fake TUI child must have emitted the fresh Done OSC and marker byte E"
        );

        // Confirm the production OSC parser actually parsed the new Done report
        // with report_seq strictly greater than round 1's Working report_seq.
        let dl_parse = Instant::now() + Duration::from_secs(2);
        let parsed_done = loop {
            let cur = crate::loops::LoopTabPort::observe(&port);
            if cur.live_job == Some(before_job)
                && cur.status == Some(crate::loops::AgentStatus::Done)
                && cur.report_seq > working_obs.report_seq
            {
                break true;
            }
            if Instant::now() >= dl_parse {
                break false;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert!(
            parsed_done,
            "production OSC parser must observe fresh Done (report_seq > working_obs.report_seq) on same (pgid, gen)"
        );

        // Confirm the scheduler woke on the real Done notification and delivered
        // round 2 immediately at 120_000 (NO clock jump to 180_000).
        let dl_wake = Instant::now() + Duration::from_secs(2);
        while handle.wake_count() == w_done && Instant::now() < dl_wake {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            handle.wake_count() > w_done,
            "scheduler must wake when real PTY OSC Done arrives on the same (pgid, gen)"
        );
        let dl2 = Instant::now() + Duration::from_secs(2);
        while count_delivered() < 2 && Instant::now() < dl2 {
            thread::sleep(Duration::from_millis(10));
        }
        let expected_two = b"\x1b[200~hello loop\x1b[201~\r\x1b[200~hello loop\x1b[201~\r";
        let received = capture.wait_for_len(expected_two.len(), Duration::from_secs(1));
        // Read persisted count BEFORE removing `store_path`!
        let final_delivered = count_delivered();

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            final_delivered, 2,
            "overdue loop MUST catch up once immediately when real Done arrives after round 1's Working (no second Working required)"
        );
        assert_eq!(
            received, expected_two,
            "PTY must receive exact 2 pastes and 2 Enters across both rounds"
        );
    }

    #[test]
    fn daemon_scheduler_runtime_save_error_revokes_ready_and_stops_writes() {
        use crate::loops::{
            CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore, LoopTabPort,
            NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-rt-savefail");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.apply_asking_snapshot(Some(&[]));
        // Conversation mismatch triggers `on_tick` -> `Stop` -> `store_ref.save(...)`.
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-mismatch".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        seed.add(
            &caller,
            NewLoopSpec {
                binding: LoopBinding {
                    channel: before.channel.clone(),
                    profile: before.profile.clone(),
                    tab_id: before.tab_id.clone(),
                    conversation_id: "conv-expected".to_owned(),
                },
                label: "rt-savefail".to_owned(),
                prompt: "hello loop".to_owned(),
                interval_ms: 60_000,
            },
            0,
        )
        .expect("seed loop");
        file_store.save(&seed.snapshot()).expect("persist seeded");

        let counting = Arc::new(CountingLoopStore {
            inner: file_store,
            load_count: AtomicU64::new(0),
            save_count: AtomicU64::new(0),
            fail_save: AtomicBool::new(false),
            hold_first_load: None,
        });
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = counting.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(state.hello_info().supports_loop_gate);

        counting.fail_save.store(true, Ordering::Release);
        clock.set_ms(120_000);
        handle.wake();

        let dl = Instant::now() + Duration::from_secs(2);
        while state.hello_info().supports_loop_gate && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        let ready_after_err = state.hello_info().supports_loop_gate;

        handle.stop_and_join();
        assert!(
            !port
                .pre_enter_observe("hello loop")
                .pasted_text_matches_verbatim,
            "runtime save failure must send 0 paste"
        );
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "runtime save failure must send 0 Enter"
        );
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            !ready_after_err,
            "runtime store save failure must revoke supports_loop_gate and exit worker"
        );
    }

    #[test]
    fn daemon_scheduler_empty_ignores_unrelated_tab_activity() {
        use crate::loops::{FileLoopStore, LoopStore};

        let (dir, store_path) = alloc_private_loop_store_dir("sched-quiet-empty");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store;
        let handle = state.attach_loop_scheduler(sched_store, clock);
        assert_eq!(handle.loop_count(), 0);
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "empty scheduler must deterministically park before bump"
        );
        let w0 = handle.wake_count();

        state.bump_status_notifier();
        state.bump_status_notifier();
        let dl = Instant::now() + Duration::from_millis(100);
        while handle.wake_count() == w0 && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        let delta = handle.wake_count().saturating_sub(w0);

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            delta, 0,
            "empty scheduler must ignore unrelated tab status notifications (woke {delta} times)"
        );
    }

    #[test]
    fn daemon_scheduler_all_paused_ignores_unrelated_tab_activity() {
        use crate::loops::{
            CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-quiet-paused");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let channel = crate::instance_name().to_owned();
        let caller = CallerContext {
            channel: channel.clone(),
            profile: "default".to_owned(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel,
                        profile: "default".to_owned(),
                        tab_id: "tab-paused-quiet".to_owned(),
                        conversation_id: "conv-paused-quiet".to_owned(),
                    },
                    label: "paused-quiet".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed paused loop");
        seed.pause(&rec.id).expect("pause loop");
        store.save(&seed.snapshot()).expect("persist paused loop");

        let state = Arc::new(DaemonState::new());
        let clock = Arc::new(FakeLoopClock::new(120_000));
        let sched_store: Arc<dyn LoopStore> = store;
        let handle = state.attach_loop_scheduler(sched_store, clock);
        assert_eq!(handle.loop_count(), 1);
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "all-paused scheduler must deterministically park before bump"
        );
        let w0 = handle.wake_count();

        state.bump_status_notifier();
        state.bump_status_notifier();
        let dl = Instant::now() + Duration::from_millis(100);
        while handle.wake_count() == w0 && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        let delta = handle.wake_count().saturating_sub(w0);

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            delta, 0,
            "all-paused scheduler must ignore unrelated tab status notifications (woke {delta} times)"
        );
    }

    #[test]
    fn daemon_scheduler_active_loop_wakes_on_status_notification() {
        use crate::loops::{
            CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("sched-quiet-active");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let channel = crate::instance_name().to_owned();
        let caller = CallerContext {
            channel: channel.clone(),
            profile: "default".to_owned(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let _rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel,
                        profile: "default".to_owned(),
                        tab_id: "tab-active-wake".to_owned(),
                        conversation_id: "conv-active-wake".to_owned(),
                    },
                    label: "active-wake".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed active loop");
        store.save(&seed.snapshot()).expect("persist active loop");

        let state = Arc::new(DaemonState::new());
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store;
        let handle = state.attach_loop_scheduler(sched_store, clock);
        assert_eq!(handle.loop_count(), 1);
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "active scheduler must deterministically park before bump"
        );
        let w0 = handle.wake_count();

        state.bump_status_notifier();
        let dl = Instant::now() + Duration::from_secs(2);
        while handle.wake_count() == w0 && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        let delta = handle.wake_count().saturating_sub(w0);

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            delta >= 1,
            "active scheduler must still wake on status notification"
        );
    }

    struct FailNthSaveStore {
        inner: Arc<crate::loops::FileLoopStore>,
        save_count: AtomicU64,
        fail_on_call: u64,
        target_loop_id: Mutex<Option<String>>,
        failed_phase: Mutex<Option<(crate::loops::AttemptOutcome, Option<u64>, usize)>>,
    }

    impl crate::loops::LoopStore for FailNthSaveStore {
        fn save(
            &self,
            snapshot: &crate::loops::LoopSnapshot,
        ) -> Result<(), crate::loops::LoopError> {
            let n = self.save_count.fetch_add(1, Ordering::AcqRel) + 1;
            if n == self.fail_on_call {
                let target = self
                    .target_loop_id
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if let Some(ref tid) = target {
                    if let Some(rec) = snapshot.records.iter().find(|r| &r.id == tid) {
                        if let Some(att) = rec.attempts.last() {
                            *self
                                .failed_phase
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner) =
                                Some((att.outcome, att.report_seq, rec.attempts.len()));
                        }
                    }
                }
                return Err(crate::loops::LoopError::StoreFailed(format!(
                    "injected deliver_due_once save #{n} failure"
                )));
            }
            self.inner.save(snapshot)
        }

        fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
            self.inner.load()
        }
    }

    #[test]
    fn daemon_scheduler_deliver_pre_paste_save_failure_closes_gate_and_blocks_sibling() {
        run_scheduler_delivery_save_failure_case("sched-fail-s1", 1);
    }

    #[test]
    fn daemon_scheduler_deliver_pre_enter_intent_save_failure_closes_gate_and_blocks_sibling() {
        run_scheduler_delivery_save_failure_case("sched-fail-s2", 2);
    }

    #[test]
    fn daemon_scheduler_deliver_post_enter_outcome_save_failure_closes_gate_and_blocks_sibling() {
        run_scheduler_delivery_save_failure_case("sched-fail-s3", 3);
    }

    fn run_scheduler_delivery_save_failure_case(label: &str, fail_on_call: u64) {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir(label);
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let capture_a = CaptureFile::new(&format!("{label}-a"));
        let capture_b = CaptureFile::new(&format!("{label}-b"));
        let trigger_a = CaptureFile::new(&format!("{label}-ta"));
        let marker_a = CaptureFile::new(&format!("{label}-ma"));
        let trigger_b = CaptureFile::new(&format!("{label}-tb"));
        let marker_b = CaptureFile::new(&format!("{label}-mb"));

        let state = Arc::new(DaemonState::new());
        let (info_a, obs_a) =
            spawn_two_round_claude_tui_in_daemon(&state, &capture_a, &trigger_a, &marker_a);
        let (info_b, obs_b) =
            spawn_two_round_claude_tui_in_daemon(&state, &capture_b, &trigger_b, &marker_b);
        state.apply_asking_snapshot(Some(&[]));
        state.set_loop_conversation_producer(
            info_a.id,
            Some(Arc::new(|_job| Some("conv-fail-a".to_owned()))),
        );
        state.set_loop_conversation_producer(
            info_b.id,
            Some(Arc::new(|_job| Some("conv-fail-b".to_owned()))),
        );

        let caller = CallerContext {
            channel: obs_a.channel.clone(),
            profile: obs_a.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let rec_a = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs_a.channel.clone(),
                        profile: obs_a.profile.clone(),
                        tab_id: obs_a.tab_id.clone(),
                        conversation_id: "conv-fail-a".to_owned(),
                    },
                    label: "fail-a".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed loop a");
        let rec_b = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: obs_b.channel.clone(),
                        profile: obs_b.profile.clone(),
                        tab_id: obs_b.tab_id.clone(),
                        conversation_id: "conv-fail-b".to_owned(),
                    },
                    label: "sibling-b".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed sibling loop b");
        let id_a = rec_a.id;
        let id_b = rec_b.id;
        file_store
            .save(&seed.snapshot())
            .expect("persist seeded loops");

        let fault_store = Arc::new(FailNthSaveStore {
            inner: Arc::clone(&file_store),
            save_count: AtomicU64::new(0),
            fail_on_call,
            target_loop_id: Mutex::new(Some(id_a.clone())),
            failed_phase: Mutex::new(None),
        });
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = fault_store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert_eq!(handle.loop_count(), 2);
        assert!(state.hello_info().supports_loop_gate);

        // Make both loop_a and sibling loop_b due simultaneously.
        clock.set_ms(60_000);
        handle.wake();

        let dl_save = Instant::now() + Duration::from_secs(2);
        while fault_store.save_count.load(Ordering::Acquire) < fail_on_call
            && Instant::now() < dl_save
        {
            thread::sleep(Duration::from_millis(5));
        }
        let saves_seen = fault_store.save_count.load(Ordering::Acquire);

        // Give the scheduler a bounded moment to react and revoke ready.
        let dl_gate = Instant::now() + Duration::from_millis(300);
        while state.hello_info().supports_loop_gate && Instant::now() < dl_gate {
            thread::sleep(Duration::from_millis(10));
        }
        let gate_after_fail = state.hello_info().supports_loop_gate;

        let expected_a: &[u8] = match fail_on_call {
            1 => b"",
            2 => b"\x1b[200~hello loop\x1b[201~",
            _ => b"\x1b[200~hello loop\x1b[201~\r",
        };
        let received_a = if expected_a.is_empty() {
            capture_a.wait_for_len(1, Duration::from_millis(200))
        } else {
            capture_a.wait_for_len(expected_a.len(), Duration::from_secs(2))
        };
        let received_b = capture_b.wait_for_len(1, Duration::from_millis(200));

        // Inspect disk state BEFORE removing `store_path`.
        let loaded = file_store.load().expect("reload store after save failure");
        let a_delivered = loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == id_a)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::Delivered)
            });
        let b_delivered = loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == id_b)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::Delivered)
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(loaded.snapshot)
            .expect("recover snapshot after save failure");
        let a_recovered_pending = recovered.get(&id_a).is_some_and(|r| r.pending_review);

        let failed_phase = *fault_store
            .failed_phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        handle.stop_and_join();
        state.shutdown();
        let final_received_a = fs::read(&capture_a.path).unwrap_or_default();
        let final_received_b = fs::read(&capture_b.path).unwrap_or_default();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            saves_seen >= fail_on_call,
            "deliver_due_once must have reached save #{fail_on_call} (saw {saves_seen})"
        );
        let (phase_outcome, phase_seq, phase_attempt_count) =
            failed_phase.expect("FailNthSaveStore must record loop_a attempted phase");
        match fail_on_call {
            1 => {
                assert_eq!(
                    phase_outcome,
                    AttemptOutcome::InFlight,
                    "save #1 must fail on pre-paste InFlight save"
                );
                assert_eq!(phase_attempt_count, 1);
                assert_eq!(
                    phase_seq,
                    Some(obs_a.report_seq),
                    "save #1 pre-paste InFlight must carry begin_report_seq"
                );
            }
            2 => {
                assert_eq!(
                    phase_outcome,
                    AttemptOutcome::InFlight,
                    "save #2 must fail on pre-Enter intent InFlight save"
                );
                assert_eq!(phase_attempt_count, 1);
                assert!(
                    phase_seq.is_some_and(|s| s >= obs_a.report_seq),
                    "save #2 pre-Enter intent must carry report_seq >= begin_report_seq"
                );
            }
            _ => {
                assert_eq!(
                    phase_outcome,
                    AttemptOutcome::Delivered,
                    "save #3 must fail on post-Enter Delivered outcome save (never Unknown)"
                );
                assert_eq!(phase_attempt_count, 1);
            }
        }
        assert_eq!(
            received_a, expected_a,
            "save #{fail_on_call} failure must produce exact bytes on loop_a (got {received_a:?}, final={final_received_a:?})"
        );
        assert!(
            !a_delivered,
            "save #{fail_on_call} failure must NEVER report loop_a as Delivered on disk"
        );
        assert!(
            received_b.is_empty() && final_received_b.is_empty() && !b_delivered,
            "save #{fail_on_call} failure must block due sibling loop_b (got {} bytes, final {} bytes, b_delivered={b_delivered})",
            received_b.len(),
            final_received_b.len()
        );
        if fail_on_call >= 2 {
            assert!(
                a_recovered_pending,
                "save #{fail_on_call} failure after persisted InFlight must recover loop_a as pending_review"
            );
        }
        assert!(
            !gate_after_fail,
            "save #{fail_on_call} failure inside deliver_due_once must revoke supports_loop_gate"
        );
    }

    #[test]
    fn loop_list_queued_command_rejected_immediately_on_shutdown_while_worker_blocked() {
        use crate::loops::{
            CallerContext, LoopClock, LoopError, LoopSnapshot, LoopStore, SnapshotLoadResult,
        };

        struct EmptyMemoryStore;
        impl LoopStore for EmptyMemoryStore {
            fn load(&self) -> Result<SnapshotLoadResult, LoopError> {
                Ok(SnapshotLoadResult {
                    snapshot: LoopSnapshot {
                        version: 2,
                        ..LoopSnapshot::default()
                    },
                    corrupt_backup: None,
                    warning: None,
                })
            }
            fn save(&self, _snapshot: &LoopSnapshot) -> Result<(), LoopError> {
                Ok(())
            }
        }

        struct BlockingClock {
            block_armed: AtomicBool,
            entered: Mutex<bool>,
            entered_cv: Condvar,
            released: Mutex<bool>,
            released_cv: Condvar,
        }
        impl BlockingClock {
            fn new() -> Self {
                Self {
                    block_armed: AtomicBool::new(false),
                    entered: Mutex::new(false),
                    entered_cv: Condvar::new(),
                    released: Mutex::new(false),
                    released_cv: Condvar::new(),
                }
            }
            fn arm_block(&self) {
                self.block_armed.store(true, Ordering::Release);
            }
            fn wait_entered(&self, timeout: Duration) -> bool {
                let deadline = Instant::now() + timeout;
                let mut g = self.entered.lock().unwrap_or_else(PoisonError::into_inner);
                while !*g {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    g = self
                        .entered_cv
                        .wait_timeout(g, deadline - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                true
            }
            fn release(&self) {
                let mut g = self.released.lock().unwrap_or_else(PoisonError::into_inner);
                *g = true;
                self.released_cv.notify_all();
            }
        }
        impl LoopClock for BlockingClock {
            fn now_ms(&self) -> u64 {
                if self.block_armed.swap(false, Ordering::AcqRel) {
                    {
                        let mut g = self.entered.lock().unwrap_or_else(PoisonError::into_inner);
                        *g = true;
                        self.entered_cv.notify_all();
                    }
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut g = self.released.lock().unwrap_or_else(PoisonError::into_inner);
                    while !*g {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        g = self
                            .released_cv
                            .wait_timeout(g, deadline - now)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0;
                    }
                }
                100_000
            }
        }

        struct ReleaseOnDrop(Arc<BlockingClock>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.release();
            }
        }

        let state = Arc::new(DaemonState::new());
        let clock = Arc::new(BlockingClock::new());
        let store: Arc<dyn LoopStore> = Arc::new(EmptyMemoryStore);
        let handle = state.attach_loop_scheduler(store, Arc::clone(&clock) as Arc<dyn LoopClock>);
        let _release_guard = ReleaseOnDrop(Arc::clone(&clock));

        // Wait until scheduler is ready and parked.
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while !state.is_loop_scheduler_ready() {
            assert!(
                Instant::now() < ready_deadline,
                "scheduler did not become ready"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            handle.wait_until_parked(Duration::from_secs(3)),
            "scheduler did not park before arming BlockingClock"
        );

        // Arm the one-shot block inside now_ms(), then wake the worker.
        clock.arm_block();
        handle.wake();
        let worker_entered = clock.wait_entered(Duration::from_secs(3));

        // While worker is strictly blocked inside now_ms():
        let sched = state
            .loop_scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("scheduler slot must exist");
        let caller = CallerContext {
            channel: crate::instance_name().into(),
            profile: "default".into(),
            verified: true,
        };
        let reply: LoopReplySlot<Vec<crate::loops::LoopRecord>> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let queued_res = sched.enqueue_command(LoopCommand::List {
            caller: caller.clone(),
            tab_id: None,
            reply: Arc::clone(&reply),
        });

        state.shutdown();

        // Check replies/rejection WHILE worker is still blocked in now_ms().
        let wait_res = wait_loop_reply(&reply, Duration::from_millis(500));
        let gate_after_shutdown = state.is_loop_scheduler_ready();
        let late_reply: LoopReplySlot<Vec<crate::loops::LoopRecord>> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let late_enqueue = sched.enqueue_command(LoopCommand::List {
            caller,
            tab_id: None,
            reply: late_reply,
        });

        // Always release barrier and stop/join worker before asserting.
        clock.release();
        handle.stop_and_join();

        assert!(worker_entered, "worker must enter BlockingClock::now_ms()");
        assert!(
            queued_res.is_ok(),
            "first LoopCommand::List must enqueue cleanly before shutdown (got {queued_res:?})"
        );
        assert!(
            !gate_after_shutdown,
            "supports_loop_gate must be false immediately after shutdown"
        );
        assert!(
            late_enqueue.is_err(),
            "new enqueue after shutdown must be rejected immediately"
        );
        match wait_res {
            Err(ref msg) if msg.contains("stopping") => {}
            other => panic!(
                "queued LoopCommand::List must be rejected immediately with scheduler stopping while worker is blocked (got {other:?})"
            ),
        }
    }

    #[cfg(target_os = "macos")]
    #[ignore]
    #[test]
    fn daemon_fg_switch_helper_entry() {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt as _;
        use std::process::{Child, Command, Stdio};

        let Some(role) = std::env::var_os("RUSTERM_TEST_FG_ROLE") else {
            return;
        };
        let dir = PathBuf::from(std::env::var_os("RUSTERM_TEST_FG_DIR").expect("fg dir"));
        let write_0600 = |name: &str, bytes: &[u8]| {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(dir.join(name))
                .expect("write helper file");
            let _ = f.write_all(bytes);
        };
        let wait_file = |name: &str, timeout: Duration| -> bool {
            let p = dir.join(name);
            let dl = Instant::now() + timeout;
            while !p.exists() && !dir.join("done").exists() {
                if Instant::now() >= dl {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
            p.exists()
        };
        let poll_read_fd0 = |out: &mut fs::File, total: &mut Vec<u8>| -> bool {
            // Only read fd 0 when our own process group actually owns kernel foreground.
            let owns_fg = unsafe { libc::tcgetpgrp(0) == libc::getpgrp() };
            if !owns_fg {
                thread::sleep(Duration::from_millis(5));
                return false;
            }
            let mut pfd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            let prc = unsafe { libc::poll(&mut pfd, 1, 10) };
            if prc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                let mut buf = [0u8; 256];
                let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let slice = &buf[..n as usize];
                    total.extend_from_slice(slice);
                    let _ = out.write_all(slice);
                    let _ = out.flush();
                    return true;
                }
            }
            false
        };

        match role.to_str() {
            Some("A") => {
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(dir.join("a_got.bin"))
                    .expect("create a_got.bin");
                write_0600("a_alive", b"1");
                if !wait_file("go_a", Duration::from_secs(5)) {
                    return;
                }
                let edge = "─".repeat(80);
                let init = format!(
                    "\x1b[?2004h\x1b]7501;state=done:app=claude-code\x07\x1b[2J\x1b[H{edge}\r\n❯ \r\n{edge}\r\nready\x1b[2;3H"
                );
                unsafe {
                    let _ = libc::write(1, init.as_ptr().cast(), init.len());
                }
                write_0600("a_emitted", b"1");
                let mut total = Vec::new();
                let mut echoed = false;
                let mut working_sent = false;
                let paste_exact = b"\x1b[200~MSG\x1b[201~";
                let paste_cr = b"\x1b[200~MSG\x1b[201~\r";
                let mut a_post_acked = false;
                let dl = Instant::now() + Duration::from_secs(8);
                while Instant::now() < dl && !dir.join("done").exists() {
                    if !a_post_acked && dir.join("ready_b").exists() {
                        write_0600("a_alive_after_switch", b"1");
                        a_post_acked = true;
                    }
                    if poll_read_fd0(&mut out, &mut total) {
                        if !echoed && total == paste_exact {
                            let redraw = "\x1b[2;1H\x1b[K❯ MSG\x1b[2;6H";
                            unsafe {
                                let _ = libc::write(1, redraw.as_ptr().cast(), redraw.len());
                            }
                            echoed = true;
                            write_0600("a_echoed", b"1");
                        } else if !working_sent && total == paste_cr {
                            let after = "\x1b[2;1H\x1b[K❯ \x1b[2;3H\x1b]7501;state=working:app=claude-code\x07";
                            unsafe {
                                let _ = libc::write(1, after.as_ptr().cast(), after.len());
                            }
                            working_sent = true;
                        }
                    }
                }
            }
            Some("B") => {
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(dir.join("b_got.bin"))
                    .expect("create b_got.bin");
                write_0600("b_alive", b"1");
                let mut total = Vec::new();
                let mut b_post_acked = false;
                let dl = Instant::now() + Duration::from_secs(8);
                while Instant::now() < dl && !dir.join("done").exists() {
                    if !b_post_acked && dir.join("ready_b").exists() {
                        write_0600("b_alive_after_switch", b"1");
                        b_post_acked = true;
                    }
                    let _ = poll_read_fd0(&mut out, &mut total);
                }
            }
            Some("leader") => {
                struct ChildGuard(Vec<Child>);
                impl Drop for ChildGuard {
                    fn drop(&mut self) {
                        for c in &mut self.0 {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                    }
                }

                // SAFETY: configures only our own private PTY slave fd 0 and
                // ignores SIGTTOU/SIGTTIN strictly inside this helper process.
                unsafe {
                    assert_eq!(libc::isatty(0), 1, "helper fd 0 must be private PTY");
                    let mut t: libc::termios = std::mem::zeroed();
                    if libc::tcgetattr(0, &mut t) == 0 {
                        libc::cfmakeraw(&mut t);
                        let _ = libc::tcsetattr(0, libc::TCSANOW, &t);
                    }
                    libc::signal(libc::SIGTTOU, libc::SIG_IGN);
                    libc::signal(libc::SIGTTIN, libc::SIG_IGN);
                }

                let exe = std::env::current_exe().expect("helper exe");
                let spawn_role = |sub_role: &str, inherit_stdout: bool| -> Child {
                    let mut cmd = Command::new(&exe);
                    crate::home::Alone::alone(&mut cmd);
                    cmd.args([
                        "--exact",
                        "daemon::tests::daemon_fg_switch_helper_entry",
                        "--ignored",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("RUSTERM_TEST_FG_ROLE", sub_role)
                    .env("RUSTERM_TEST_FG_DIR", &dir)
                    .env("RUSTERM_TEST_HOME", &dir)
                    .env("HOME", &dir)
                    .env("TMPDIR", &dir)
                    .env("PATH", "/usr/bin:/bin")
                    .current_dir(&dir)
                    .stdin(Stdio::inherit())
                    .stdout(if inherit_stdout {
                        Stdio::inherit()
                    } else {
                        Stdio::null()
                    })
                    .stderr(Stdio::null())
                    .process_group(0);
                    cmd.spawn().expect("spawn helper child")
                };

                let child_a = spawn_role("A", true);
                let child_b = spawn_role("B", false);
                let pid_a = child_a.id() as libc::pid_t;
                let pid_b = child_b.id() as libc::pid_t;
                let mut children = ChildGuard(vec![child_a, child_b]);

                let safe_set_fg = |pid: libc::pid_t| {
                    // SAFETY: verify fd 0 is a tty, same session, and child is its own group leader.
                    unsafe {
                        assert_eq!(libc::isatty(0), 1, "fd 0 must remain a tty");
                        assert_eq!(
                            libc::getsid(0),
                            libc::getsid(pid),
                            "child must share private PTY session"
                        );
                        assert_eq!(libc::getpgid(pid), pid, "child must lead its own pgrp");
                        assert_eq!(libc::tcsetpgrp(0, pid), 0, "tcsetpgrp failed");
                    }
                };

                write_0600("pgid_a", pid_a.to_string().as_bytes());
                write_0600("pgid_b", pid_b.to_string().as_bytes());
                if !wait_file("a_alive", Duration::from_secs(5))
                    || !wait_file("b_alive", Duration::from_secs(5))
                {
                    write_0600("done", b"1");
                    return;
                }

                safe_set_fg(pid_a);
                write_0600("go_a", b"1");
                if !wait_file("a_emitted", Duration::from_secs(5)) {
                    write_0600("done", b"1");
                    return;
                }
                write_0600("ready_a", b"1");

                let dl = Instant::now() + Duration::from_secs(8);
                let mut switched = false;
                let mut switched_back = false;
                while Instant::now() < dl && !dir.join("done").exists() {
                    if !switched && dir.join("switch_to_b").exists() {
                        let a_alive = matches!(children.0[0].try_wait(), Ok(None));
                        let b_alive = matches!(children.0[1].try_wait(), Ok(None));
                        assert!(
                            a_alive && b_alive,
                            "A and B must be alive before switch (a={a_alive}, b={b_alive})"
                        );
                        safe_set_fg(pid_b);
                        let a_still = matches!(children.0[0].try_wait(), Ok(None));
                        let b_still = matches!(children.0[1].try_wait(), Ok(None));
                        assert!(
                            a_still && b_still,
                            "A and B must remain alive after switch (a={a_still}, b={b_still})"
                        );
                        switched = true;
                        write_0600("ready_b", b"1");
                    }
                    if switched && !switched_back && dir.join("switch_to_a").exists() {
                        let a_alive = matches!(children.0[0].try_wait(), Ok(None));
                        let b_alive = matches!(children.0[1].try_wait(), Ok(None));
                        assert!(
                            a_alive && b_alive,
                            "A and B must be alive before switch back to A (a={a_alive}, b={b_alive})"
                        );
                        safe_set_fg(pid_a);
                        let a_still = matches!(children.0[0].try_wait(), Ok(None));
                        let b_still = matches!(children.0[1].try_wait(), Ok(None));
                        assert!(
                            a_still && b_still,
                            "A and B must remain alive after switch back to A (a={a_still}, b={b_still})"
                        );
                        switched_back = true;
                        write_0600("ready_a_back", b"1");
                    }
                    thread::sleep(Duration::from_millis(5));
                }

                write_0600("done", b"1");
                let drain_dl = Instant::now() + Duration::from_millis(400);
                while Instant::now() < drain_dl {
                    if children
                        .0
                        .iter_mut()
                        .all(|c| !matches!(c.try_wait(), Ok(None)))
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                drop(children);
            }
            _ => {}
        }
    }

    #[cfg(target_os = "macos")]
    fn run_kernel_fg_switch_case(mode: &str) {
        use crate::loops::{
            AttemptOutcome, AttemptSource, CallerContext, DaemonLoopDriver, LoopEngine,
            LoopSnapshot, LoopStore, NewLoopSpec, QuestionState, SnapshotLoadResult,
            MIN_INTERVAL_MS,
        };
        use std::os::unix::fs::DirBuilderExt;

        struct NoopStore;
        impl LoopStore for NoopStore {
            fn load(&self) -> Result<SnapshotLoadResult, crate::loops::LoopError> {
                Ok(SnapshotLoadResult {
                    snapshot: LoopSnapshot {
                        version: 2,
                        ..LoopSnapshot::default()
                    },
                    corrupt_backup: None,
                    warning: None,
                })
            }
            fn save(&self, _snapshot: &LoopSnapshot) -> Result<(), crate::loops::LoopError> {
                Ok(())
            }
        }

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = fs::write(self.0.join("done"), b"1");
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        static FG_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = (0..64)
            .find_map(|_| {
                let n = FG_SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rfg-{}-{mode}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 dir failed: {e}"),
                }
            })
            .expect("alloc private fg test dir");
        let dir_guard = DirGuard(dir.clone());

        let state = Arc::new(DaemonState::new());
        let exe = std::env::current_exe().expect("current test exe");
        let mut opts = SpawnOptions::new(&exe, &dir)
            .args([
                "--exact",
                "daemon::tests::daemon_fg_switch_helper_entry",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RUSTERM_TEST_FG_ROLE", "leader")
            .env("RUSTERM_TEST_FG_DIR", &dir)
            .env("RUSTERM_TEST_HOME", &dir)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin");
        crate::home::Alone::alone(&mut opts);
        let info = state
            .spawn_session(SpawnSessionRequest {
                binding: crate::profiles::Binding::default(),
                workspace: "ws".into(),
                options: WireSpawnOptions::from(&opts),
                fallback: false,
                asked: None,
            })
            .expect("spawn private fg leader");

        let wait_file = |name: &str, timeout: Duration| -> bool {
            let p = dir.join(name);
            let dl = Instant::now() + timeout;
            while !p.exists() {
                if Instant::now() >= dl {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
            true
        };
        assert!(
            wait_file("ready_a", Duration::from_secs(5)),
            "ready_a timeout"
        );
        let pgid_a: i32 = fs::read_to_string(dir.join("pgid_a"))
            .expect("read pgid_a")
            .trim()
            .parse()
            .expect("parse pgid_a");
        let pgid_b: i32 = fs::read_to_string(dir.join("pgid_b"))
            .expect("read pgid_b")
            .trim()
            .parse()
            .expect("parse pgid_b");
        assert_ne!(pgid_a, pgid_b);

        let managed = state.get_managed(info.id).expect("managed session");
        let term = managed.transport.terminal();
        let obs_dl = Instant::now() + Duration::from_secs(3);
        while term.loop_status_snapshot(None).and_then(|s| s.job_id) != Some(pgid_a as u32)
            && Instant::now() < obs_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(term.test_kernel_fg_pgid(), Some(pgid_a));
        assert_eq!(
            term.loop_status_snapshot(None).and_then(|s| s.job_id),
            Some(pgid_a as u32)
        );

        // Keep conversation producer returning A even after kernel foreground switches to B.
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-a".to_owned()))),
        );
        state.set_loop_question_state(info.id, QuestionState::None);

        let port = state.loop_tab_port(info.id).expect("loop tab port");
        let mut engine = LoopEngine::new();
        let caller = CallerContext {
            channel: crate::instance_name().into(),
            profile: "default".into(),
            verified: true,
        };
        let tab_id = info.tab_id.clone().expect("tab_id");
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: crate::loops::LoopBinding {
                        channel: crate::instance_name().into(),
                        profile: "default".into(),
                        tab_id,
                        conversation_id: "conv-a".into(),
                    },
                    label: "fg-test".into(),
                    prompt: "MSG".into(),
                    interval_ms: MIN_INTERVAL_MS,
                },
                0,
            )
            .expect("add loop");
        let mut driver = DaemonLoopDriver::new(engine, Arc::new(NoopStore));

        let mut hook_echoed = false;
        let result = match mode {
            "before_paste" => {
                let _ = fs::write(dir.join("switch_to_b"), b"1");
                assert!(
                    wait_file("ready_b", Duration::from_secs(3)),
                    "ready_b timeout"
                );
                assert!(
                    wait_file("a_alive_after_switch", Duration::from_secs(3)),
                    "A must send fresh post-switch liveness proof"
                );
                assert!(
                    wait_file("b_alive_after_switch", Duration::from_secs(3)),
                    "B must send fresh post-switch liveness proof"
                );
                assert_eq!(term.test_kernel_fg_pgid(), Some(pgid_b));
                assert_eq!(
                    term.loop_status_snapshot(None).and_then(|s| s.job_id),
                    Some(pgid_a as u32),
                    "precondition: stale OSC snapshot still names A while kernel foreground is B"
                );
                assert!(
                    fs::read(dir.join("b_got.bin"))
                        .expect("b_got.bin must exist")
                        .is_empty(),
                    "precondition: B must have received 0 bytes before deliver_due_once"
                );
                driver.deliver_due_once(&rec.id, AttemptSource::Scheduled, MIN_INTERVAL_MS, &port)
            }
            "after_paste" => {
                let dir_hook = dir.clone();
                let term_hook = Arc::clone(term);
                let echoed_flag = Arc::new(AtomicBool::new(false));
                let echoed_cb = Arc::clone(&echoed_flag);
                let res = driver.deliver_due_once_with_hook(
                    &rec.id,
                    AttemptSource::Scheduled,
                    MIN_INTERVAL_MS,
                    &port,
                    move |_eng, _p| {
                        // Wait until A has received exact paste & echoed it verbatim (no CR yet).
                        let dl = Instant::now() + Duration::from_secs(3);
                        while !dir_hook.join("a_echoed").exists() && Instant::now() < dl {
                            thread::sleep(Duration::from_millis(5));
                        }
                        if dir_hook.join("a_echoed").exists() {
                            echoed_cb.store(true, Ordering::Release);
                        }
                        let a_pre = fs::read(dir_hook.join("a_got.bin")).expect("a_got.bin must exist");
                        assert_eq!(
                            a_pre, b"\x1b[200~MSG\x1b[201~",
                            "A must receive exact bracketed paste with NO Enter before switching to B (got {a_pre:?})"
                        );
                        let _ = fs::write(dir_hook.join("switch_to_b"), b"1");
                        let dl2 = Instant::now() + Duration::from_secs(3);
                        while !(dir_hook.join("ready_b").exists()
                            && dir_hook.join("a_alive_after_switch").exists()
                            && dir_hook.join("b_alive_after_switch").exists())
                            && Instant::now() < dl2
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        assert!(dir_hook.join("ready_b").exists(), "ready_b timeout in hook");
                        assert!(
                            dir_hook.join("a_alive_after_switch").exists(),
                            "A fresh post-switch liveness proof missing in hook"
                        );
                        assert!(
                            dir_hook.join("b_alive_after_switch").exists(),
                            "B fresh post-switch liveness proof missing in hook"
                        );
                        assert_eq!(
                            term_hook.test_kernel_fg_pgid(),
                            Some(pgid_b),
                            "kernel foreground must truly be B inside after_paste hook"
                        );
                        assert_eq!(
                            term_hook.loop_status_snapshot(None).and_then(|s| s.job_id),
                            Some(pgid_a as u32),
                            "stale OSC snapshot must still name A inside after_paste hook"
                        );
                        let b_pre = fs::read(dir_hook.join("b_got.bin")).expect("b_got.bin must exist");
                        assert!(
                            b_pre.is_empty(),
                            "B must have 0 bytes before Enter decision in hook (got {b_pre:?})"
                        );
                    },
                );
                hook_echoed = echoed_flag.load(Ordering::Acquire);
                res
            }
            _ => driver.deliver_due_once(&rec.id, AttemptSource::Scheduled, MIN_INTERVAL_MS, &port),
        };

        // Bounded drain so any bytes written to B are captured before checking.
        thread::sleep(Duration::from_millis(120));
        let a_got = fs::read(dir.join("a_got.bin")).expect("a_got.bin must exist");
        let b_got = fs::read(dir.join("b_got.bin")).expect("b_got.bin must exist");
        let _ = fs::write(dir.join("done"), b"1");
        state.shutdown();
        drop(dir_guard);

        match mode {
            "before_paste" => {
                let blocked = match &result {
                    Err(_) => true,
                    Ok(run) => run.outcome.attempt.outcome == AttemptOutcome::UnknownAfterCrash,
                };
                assert!(
                    blocked,
                    "pre-paste foreground switch A->B must refuse or stay Unknown (got {result:?})"
                );
                assert!(
                    b_got.is_empty(),
                    "ZERO bytes may be written to new foreground B (got {b_got:?})"
                );
            }
            "after_paste" => {
                assert!(
                    hook_echoed,
                    "A must have received exact paste and echoed verbatim MSG before switching to B"
                );
                let outcome = result.expect("after_paste must return UnknownAfterCrash outcome");
                assert_eq!(
                    outcome.outcome.attempt.outcome,
                    AttemptOutcome::UnknownAfterCrash,
                    "mid-delivery foreground switch A->B must mark UnknownAfterCrash"
                );
                assert!(
                    !b_got.contains(&b'\r'),
                    "ZERO Enter may be written to new foreground B (got {b_got:?})"
                );
            }
            _ => {
                let outcome = result.expect("control delivery to A must succeed");
                assert_eq!(outcome.outcome.attempt.outcome, AttemptOutcome::Delivered);
                assert_eq!(
                    a_got, b"\x1b[200~MSG\x1b[201~\r",
                    "control must deliver bracketed MSG + CR to A (got {a_got:?})"
                );
                assert!(b_got.is_empty());
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn loop_delivery_refuses_before_paste_when_kernel_foreground_switches_to_b() {
        run_kernel_fg_switch_case("before_paste");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn loop_delivery_blocks_enter_when_kernel_foreground_switches_after_paste() {
        run_kernel_fg_switch_case("after_paste");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn loop_delivery_succeeds_when_kernel_foreground_stays_on_a() {
        run_kernel_fg_switch_case("control");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn loop_delivery_queued_paste_not_written_to_b_when_fg_switches_before_io_write() {
        use crate::loops::{
            AttemptOutcome, AttemptSource, CallerContext, DaemonLoopDriver, LoopEngine,
            LoopSnapshot, LoopStore, NewLoopSpec, QuestionState, SnapshotLoadResult,
            MIN_INTERVAL_MS,
        };
        use std::os::unix::fs::DirBuilderExt;

        struct NoopStore;
        impl LoopStore for NoopStore {
            fn load(&self) -> Result<SnapshotLoadResult, crate::loops::LoopError> {
                Ok(SnapshotLoadResult {
                    snapshot: LoopSnapshot {
                        version: 2,
                        ..LoopSnapshot::default()
                    },
                    corrupt_backup: None,
                    warning: None,
                })
            }
            fn save(&self, _snapshot: &LoopSnapshot) -> Result<(), crate::loops::LoopError> {
                Ok(())
            }
        }

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = fs::write(self.0.join("done"), b"1");
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        static FGQ_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = (0..64)
            .find_map(|_| {
                let n = FGQ_SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rfgq-{}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 dir failed: {e}"),
                }
            })
            .expect("alloc private fgq test dir");
        let dir_guard = DirGuard(dir.clone());

        let state = Arc::new(DaemonState::new());
        let exe = std::env::current_exe().expect("current test exe");
        let mut opts = SpawnOptions::new(&exe, &dir)
            .args([
                "--exact",
                "daemon::tests::daemon_fg_switch_helper_entry",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RUSTERM_TEST_FG_ROLE", "leader")
            .env("RUSTERM_TEST_FG_DIR", &dir)
            .env("RUSTERM_TEST_HOME", &dir)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin");
        crate::home::Alone::alone(&mut opts);
        let info = state
            .spawn_session(SpawnSessionRequest {
                binding: crate::profiles::Binding::default(),
                workspace: "ws".into(),
                options: WireSpawnOptions::from(&opts),
                fallback: false,
                asked: None,
            })
            .expect("spawn private fgq leader");

        let wait_file = |name: &str, timeout: Duration| -> bool {
            let p = dir.join(name);
            let dl = Instant::now() + timeout;
            while !p.exists() {
                if Instant::now() >= dl {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
            true
        };
        assert!(
            wait_file("ready_a", Duration::from_secs(5)),
            "ready_a timeout"
        );
        let pgid_a: i32 = fs::read_to_string(dir.join("pgid_a"))
            .expect("read pgid_a")
            .trim()
            .parse()
            .expect("parse pgid_a");
        let pgid_b: i32 = fs::read_to_string(dir.join("pgid_b"))
            .expect("read pgid_b")
            .trim()
            .parse()
            .expect("parse pgid_b");
        assert_ne!(pgid_a, pgid_b);

        let managed = state.get_managed(info.id).expect("managed session");
        let term = managed.transport.terminal();
        let obs_dl = Instant::now() + Duration::from_secs(3);
        while term.loop_status_snapshot(None).and_then(|s| s.job_id) != Some(pgid_a as u32)
            && Instant::now() < obs_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(term.test_kernel_fg_pgid(), Some(pgid_a));
        assert_eq!(
            term.loop_status_snapshot(None).and_then(|s| s.job_id),
            Some(pgid_a as u32)
        );

        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-a".to_owned()))),
        );
        state.set_loop_question_state(info.id, QuestionState::None);

        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let dir_hook = dir.clone();
        let term_hook = Arc::clone(term);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let saw_fg_b = Arc::new(AtomicBool::new(false));
        let saw_fg_b_cb = Arc::clone(&saw_fg_b);
        let saw_stale_a = Arc::new(AtomicBool::new(false));
        let saw_stale_a_cb = Arc::clone(&saw_stale_a);
        let saw_alive = Arc::new(AtomicBool::new(false));
        let saw_alive_cb = Arc::clone(&saw_alive);

        // One-shot per-Terminal hook right before `master.write()` in `terminal/io.rs`.
        // Runs with NEITHER `input` lock NOR `screen` lock held.
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            hook_fired_cb.store(true, Ordering::Release);
            let _ = fs::write(dir_hook.join("switch_to_b"), b"1");
            let dl = Instant::now() + Duration::from_secs(3);
            while !(dir_hook.join("ready_b").exists()
                && dir_hook.join("a_alive_after_switch").exists()
                && dir_hook.join("b_alive_after_switch").exists())
                && Instant::now() < dl
            {
                thread::sleep(Duration::from_millis(5));
            }
            if dir_hook.join("ready_b").exists()
                && dir_hook.join("a_alive_after_switch").exists()
                && dir_hook.join("b_alive_after_switch").exists()
            {
                saw_alive_cb.store(true, Ordering::Release);
            }
            if term_hook.test_kernel_fg_pgid() == Some(pgid_b) {
                saw_fg_b_cb.store(true, Ordering::Release);
            }
            if term_hook.loop_status_snapshot(None).and_then(|s| s.job_id) == Some(pgid_a as u32) {
                saw_stale_a_cb.store(true, Ordering::Release);
            }
        })));

        let port = state.loop_tab_port(info.id).expect("loop tab port");
        let mut engine = LoopEngine::new();
        let caller = CallerContext {
            channel: crate::instance_name().into(),
            profile: "default".into(),
            verified: true,
        };
        let tab_id = info.tab_id.clone().expect("tab_id");
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: crate::loops::LoopBinding {
                        channel: crate::instance_name().into(),
                        profile: "default".into(),
                        tab_id,
                        conversation_id: "conv-a".into(),
                    },
                    label: "fgq-test".into(),
                    prompt: "MSG".into(),
                    interval_ms: MIN_INTERVAL_MS,
                },
                0,
            )
            .expect("add loop");
        let mut driver = DaemonLoopDriver::new(engine, Arc::new(NoopStore));
        let result =
            driver.deliver_due_once(&rec.id, AttemptSource::Scheduled, MIN_INTERVAL_MS, &port);

        thread::sleep(Duration::from_millis(120));
        let b_after_loop = fs::read(dir.join("b_got.bin")).expect("b_got.bin must exist");

        // Verify normal human input still works on B after the blocked loop paste.
        let _ = state.get_transport(info.id).expect("t").write_user(b"h");
        let human_dl = Instant::now() + Duration::from_secs(2);
        let mut b_after_human = Vec::new();
        while Instant::now() < human_dl {
            b_after_human = fs::read(dir.join("b_got.bin")).unwrap_or_default();
            if b_after_human.contains(&b'h') {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let _ = fs::write(dir.join("done"), b"1");
        state.shutdown();
        drop(dir_guard);

        assert!(
            hook_fired.load(Ordering::Acquire),
            "before_master_write_hook must have fired for queued loop paste"
        );
        assert_eq!(
            *saw_queued.lock().unwrap_or_else(PoisonError::into_inner),
            b"\x1b[200~MSG\x1b[201~",
            "queued bytes inside hook must be the exact loop paste not yet written"
        );
        assert!(
            saw_alive.load(Ordering::Acquire),
            "A and B must both be alive after switching to B inside hook"
        );
        assert!(
            saw_fg_b.load(Ordering::Acquire),
            "kernel foreground must be B inside hook"
        );
        assert!(
            saw_stale_a.load(Ordering::Acquire),
            "stale OSC snapshot must still name A inside hook"
        );
        let not_delivered = match &result {
            Err(_) => true,
            Ok(run) => run.outcome.attempt.outcome != AttemptOutcome::Delivered,
        };
        assert!(
            not_delivered,
            "queued loop paste switched to B before master.write must NOT report Delivered (got {result:?})"
        );
        assert!(
            b_after_loop.is_empty(),
            "ZERO loop bytes may be written to new foreground B after io.rs hook releases (got {b_after_loop:?})"
        );
        assert_eq!(
            b_after_human, b"h",
            "normal human input must still reach B cleanly with zero stale loop bytes (got {b_after_human:?})"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn loop_delivery_queued_enter_not_written_to_b_when_fg_switches_before_io_write() {
        use crate::loops::{
            AttemptOutcome, AttemptSource, CallerContext, DaemonLoopDriver, LoopEngine,
            LoopSnapshot, LoopStore, NewLoopSpec, QuestionState, SnapshotLoadResult,
            MIN_INTERVAL_MS,
        };
        use std::os::unix::fs::DirBuilderExt;

        struct NoopStore;
        impl LoopStore for NoopStore {
            fn load(&self) -> Result<SnapshotLoadResult, crate::loops::LoopError> {
                Ok(SnapshotLoadResult {
                    snapshot: LoopSnapshot {
                        version: 2,
                        ..LoopSnapshot::default()
                    },
                    corrupt_backup: None,
                    warning: None,
                })
            }
            fn save(&self, _snapshot: &LoopSnapshot) -> Result<(), crate::loops::LoopError> {
                Ok(())
            }
        }

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = fs::write(self.0.join("done"), b"1");
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        static FGE_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = (0..64)
            .find_map(|_| {
                let n = FGE_SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rfge-{}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 dir failed: {e}"),
                }
            })
            .expect("alloc private rfge test dir");
        let dir_guard = DirGuard(dir.clone());

        let state = Arc::new(DaemonState::new());
        let exe = std::env::current_exe().expect("current test exe");
        let mut opts = SpawnOptions::new(&exe, &dir)
            .args([
                "--exact",
                "daemon::tests::daemon_fg_switch_helper_entry",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RUSTERM_TEST_FG_ROLE", "leader")
            .env("RUSTERM_TEST_FG_DIR", &dir)
            .env("RUSTERM_TEST_HOME", &dir)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin");
        crate::home::Alone::alone(&mut opts);
        let info = state
            .spawn_session(SpawnSessionRequest {
                binding: crate::profiles::Binding::default(),
                workspace: "ws".into(),
                options: WireSpawnOptions::from(&opts),
                fallback: false,
                asked: None,
            })
            .expect("spawn private fg enter leader");

        let wait_file = |name: &str, timeout: Duration| -> bool {
            let p = dir.join(name);
            let dl = Instant::now() + timeout;
            while !p.exists() {
                if Instant::now() >= dl {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
            true
        };
        assert!(
            wait_file("ready_a", Duration::from_secs(5)),
            "ready_a timeout"
        );
        let pgid_a: i32 = fs::read_to_string(dir.join("pgid_a"))
            .expect("read pgid_a")
            .trim()
            .parse()
            .expect("parse pgid_a");
        let pgid_b: i32 = fs::read_to_string(dir.join("pgid_b"))
            .expect("read pgid_b")
            .trim()
            .parse()
            .expect("parse pgid_b");
        assert_ne!(pgid_a, pgid_b);

        let managed = state.get_managed(info.id).expect("managed session");
        let term = managed.transport.terminal();
        let obs_dl = Instant::now() + Duration::from_secs(3);
        while term.loop_status_snapshot(None).and_then(|s| s.job_id) != Some(pgid_a as u32)
            && Instant::now() < obs_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(term.test_kernel_fg_pgid(), Some(pgid_a));
        assert_eq!(
            term.loop_status_snapshot(None).and_then(|s| s.job_id),
            Some(pgid_a as u32)
        );

        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-a".to_owned()))),
        );
        state.set_loop_question_state(info.id, QuestionState::None);

        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let echoed_ok = Arc::new(AtomicBool::new(false));
        let echoed_ok_cb = Arc::clone(&echoed_ok);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let saw_alive = Arc::new(AtomicBool::new(false));
        let saw_alive_cb = Arc::clone(&saw_alive);
        let saw_fg_b = Arc::new(AtomicBool::new(false));
        let saw_fg_b_cb = Arc::clone(&saw_fg_b);
        let saw_stale_a = Arc::new(AtomicBool::new(false));
        let saw_stale_a_cb = Arc::clone(&saw_stale_a);
        let dir_after = dir.clone();
        let term_after = Arc::clone(term);
        let state_after = Arc::clone(&state);

        let port = state.loop_tab_port(info.id).expect("loop tab port");
        let mut engine = LoopEngine::new();
        let caller = CallerContext {
            channel: crate::instance_name().into(),
            profile: "default".into(),
            verified: true,
        };
        let tab_id = info.tab_id.clone().expect("tab_id");
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: crate::loops::LoopBinding {
                        channel: crate::instance_name().into(),
                        profile: "default".into(),
                        tab_id,
                        conversation_id: "conv-a".into(),
                    },
                    label: "fg-enter-q".into(),
                    prompt: "MSG".into(),
                    interval_ms: MIN_INTERVAL_MS,
                },
                0,
            )
            .expect("add loop");
        let mut driver = DaemonLoopDriver::new(engine, Arc::new(NoopStore));

        let result = driver.deliver_due_once_with_hook(
            &rec.id,
            AttemptSource::Scheduled,
            MIN_INTERVAL_MS,
            &port,
            move |_eng, _p| {
                // Only install the Enter-time hook after A received exact paste,
                // echoed it verbatim, and STILL owns kernel foreground.
                let dl = Instant::now() + Duration::from_secs(3);
                while !dir_after.join("a_echoed").exists() && Instant::now() < dl {
                    thread::sleep(Duration::from_millis(5));
                }
                let a_pre = fs::read(dir_after.join("a_got.bin")).expect("a_got.bin must exist");
                if dir_after.join("a_echoed").exists()
                    && a_pre == b"\x1b[200~MSG\x1b[201~"
                    && term_after.test_kernel_fg_pgid() == Some(pgid_a)
                {
                    echoed_ok_cb.store(true, Ordering::Release);
                }

                // Buffer a non-scheduled real human key while delivery lock is held.
                let resp = dispatch_request(
                    &state_after,
                    DaemonRequest::WriteUser {
                        id: info.id,
                        bytes_b64: BASE64.encode(b"h"),
                    },
                );
                assert!(
                    matches!(resp, DaemonResponse::Ok),
                    "human WriteUser must buffer cleanly while lock is held (got {resp:?})"
                );

                let dir_io = dir_after.clone();
                let term_io = Arc::clone(&term_after);
                term_after.set_test_before_master_write_hook(Some(Box::new(move |queued| {
                    *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
                    hook_fired_cb.store(true, Ordering::Release);
                    let _ = fs::write(dir_io.join("switch_to_b"), b"1");
                    let dl2 = Instant::now() + Duration::from_secs(3);
                    while !(dir_io.join("ready_b").exists()
                        && dir_io.join("a_alive_after_switch").exists()
                        && dir_io.join("b_alive_after_switch").exists())
                        && Instant::now() < dl2
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    if dir_io.join("ready_b").exists()
                        && dir_io.join("a_alive_after_switch").exists()
                        && dir_io.join("b_alive_after_switch").exists()
                    {
                        saw_alive_cb.store(true, Ordering::Release);
                    }
                    if term_io.test_kernel_fg_pgid() == Some(pgid_b) {
                        saw_fg_b_cb.store(true, Ordering::Release);
                    }
                    if term_io.loop_status_snapshot(None).and_then(|s| s.job_id)
                        == Some(pgid_a as u32)
                    {
                        saw_stale_a_cb.store(true, Ordering::Release);
                    }
                })));
            },
        );

        let drain_dl = Instant::now() + Duration::from_secs(2);
        let mut b_got = Vec::new();
        while Instant::now() < drain_dl {
            b_got = fs::read(dir.join("b_got.bin")).unwrap_or_default();
            if b_got.contains(&b'h') {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::write(dir.join("done"), b"1");
        state.shutdown();
        drop(dir_guard);

        assert!(
            echoed_ok.load(Ordering::Acquire),
            "A must receive exact paste and remain foreground before installing Enter hook"
        );
        assert!(
            hook_fired.load(Ordering::Acquire),
            "before_master_write_hook must fire for queued Enter"
        );
        assert_eq!(
            *saw_queued.lock().unwrap_or_else(PoisonError::into_inner),
            b"\r",
            "queued bytes inside Enter hook must be exact CR"
        );
        assert!(
            saw_alive.load(Ordering::Acquire),
            "A and B must stay alive after switching to B inside Enter hook"
        );
        assert!(
            saw_fg_b.load(Ordering::Acquire),
            "kernel foreground must be B inside Enter hook"
        );
        assert!(
            saw_stale_a.load(Ordering::Acquire),
            "stale OSC snapshot must still name A inside Enter hook"
        );
        let outcome = result.expect("queued Enter switch must return UnknownAfterCrash");
        assert_eq!(
            outcome.outcome.attempt.outcome,
            AttemptOutcome::UnknownAfterCrash,
            "queued Enter switched to B before master.write must mark UnknownAfterCrash"
        );
        assert!(
            !b_got.contains(&b'\r'),
            "ZERO Enter may be written to new foreground B (got {b_got:?})"
        );
        assert_eq!(
            b_got, b"h",
            "buffered non-scheduled human key b\"h\" must still arrive on B without Enter (got {b_got:?})"
        );
    }

    fn seed_single_due_loop(
        store: &Arc<crate::loops::FileLoopStore>,
        channel: &str,
        profile: &str,
        tab_id: &str,
        conversation_id: &str,
        label: &str,
        interval_ms: u64,
    ) -> String {
        use crate::loops::{CallerContext, LoopBinding, LoopEngine, LoopStore, NewLoopSpec};

        let caller = CallerContext {
            channel: channel.to_owned(),
            profile: profile.to_owned(),
            verified: true,
        };
        let mut engine = LoopEngine::new();
        let rec = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: channel.to_owned(),
                        profile: profile.to_owned(),
                        tab_id: tab_id.to_owned(),
                        conversation_id: conversation_id.to_owned(),
                    },
                    label: label.to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms,
                },
                0,
            )
            .expect("seed loop");
        store.save(&engine.snapshot()).expect("persist seeded loop");
        rec.id
    }

    fn delivered_count_in_store(store: &crate::loops::FileLoopStore, loop_id: &str) -> usize {
        use crate::loops::{AttemptOutcome, LoopStore};

        store
            .load()
            .expect("reload loops.json")
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            })
    }

    fn run_due_cycle_and_assert_parked(
        handle: &LoopSchedulerHandle,
        clock: &FakeLoopClock,
        due_ms: u64,
    ) {
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "scheduler must park before advancing clock"
        );
        let w0 = handle.wake_count();
        clock.set_ms(due_ms);
        handle.wake();
        let wake_dl = Instant::now() + Duration::from_secs(2);
        while handle.wake_count() <= w0 {
            assert!(
                Instant::now() < wake_dl,
                "scheduler wake_count did not advance after waking due loop"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "scheduler must park again after evaluating due loop"
        );
    }

    fn spawn_untrusted_raw_claude_tui_over_wire(
        client: &crate::daemon_client::DaemonClient,
        tab_id: &str,
    ) -> SessionInfo {
        let edge = "─".repeat(80);
        // Disable `-icrnl` and require an exact `0x0d` byte before emitting `state=working`.
        // Never emit Working on read failure or timeout.
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
             else \
               printf '\\033[2;1H\\033[K❯ PASTE_MISMATCH\\033[2;17H'; \
             fi; \
             cr=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$cr\" = '0d' ]; then \
               printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[2;3H'; \
             fi; \
             exec /bin/cat"
        );
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg",
            "rusterm-shell",
            &inner,
        ]);
        options.env.push((
            crate::tab_id::VARIABLE.into(),
            std::ffi::OsString::from(tab_id),
        ));
        options.alone();
        let req = SpawnSessionRequest::from_options("ws".into(), options, false);
        client
            .spawn_session(req)
            .expect("raw wire spawn_session over private DaemonServer")
    }

    #[test]
    fn untrusted_raw_spawn_cannot_become_loop_delivery_target() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("trust-raw-target");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let server = DaemonServer::start_with_state(dir.join("rpc.sock"), Arc::clone(&state))
            .expect("start private DaemonServer");
        let client = crate::daemon_client::DaemonClient::connect(server.socket_path())
            .expect("connect private DaemonClient");

        let tab_id = crate::tab_id::new();
        let info = spawn_untrusted_raw_claude_tui_over_wire(&client, &tab_id);
        let managed = state.get_managed(info.id).expect("raw managed session");
        assert_eq!(managed.origin, SessionOrigin::UntrustedRawWire);

        let before = wait_for_responder_ready(&state, &info, true);
        // Grant the same synthetic prerequisites a trusted session would have so
        // the ONLY difference under test is `SessionOrigin::UntrustedRawWire`.
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-raw-untrusted".to_owned()))),
        );

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &tab_id,
            "conv-raw-untrusted",
            "raw-target",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        let typed_before = managed.transport.terminal().test_input_typed();
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let port = state.loop_tab_port(info.id).expect("port");
        let seq_after = port.observe().report_seq;
        let typed_after = managed.transport.terminal().test_input_typed();
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        drop(client);
        state.shutdown();
        drop(server);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            delivered, 0,
            "untrusted raw SpawnSession must never become a loop delivery target"
        );
        assert_eq!(
            typed_after, typed_before,
            "untrusted raw SpawnSession must receive zero paste/Enter bytes"
        );
        assert_eq!(
            seq_after, before.report_seq,
            "untrusted raw SpawnSession must not receive loop Enter"
        );
    }

    #[test]
    fn untrusted_raw_spawn_with_same_tab_id_does_not_block_trusted_direct_loop() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("trust-same-id");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, trusted_info, before) = spawn_empty_claude_tui_in_daemon();
        let server = DaemonServer::start_with_state(dir.join("rpc.sock"), Arc::clone(&state))
            .expect("start private DaemonServer");
        let client = crate::daemon_client::DaemonClient::connect(server.socket_path())
            .expect("connect private DaemonClient");

        let trusted_tab_id = before.tab_id.clone();
        assert_eq!(
            state.get_managed(trusted_info.id).expect("trusted").origin,
            SessionOrigin::TrustedDirect
        );
        state.set_loop_question_state(trusted_info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            trusted_info.id,
            Some(Arc::new(|_job| Some("conv-trusted-same-id".to_owned()))),
        );

        // Spawn an untrusted raw session over the real wire claiming the exact same `(profile, tab_id)`.
        let mut raw_opts = SpawnOptions::new("/bin/sh", "/tmp").args(["-c", "exec /bin/cat"]);
        raw_opts.env.push((
            crate::tab_id::VARIABLE.into(),
            std::ffi::OsString::from(&trusted_tab_id),
        ));
        raw_opts.alone();
        let raw_req = SpawnSessionRequest::from_options("ws".into(), raw_opts, false);
        let raw_info = client
            .spawn_session(raw_req)
            .expect("raw colliding spawn over private wire");
        assert_eq!(
            state.get_managed(raw_info.id).expect("raw").origin,
            SessionOrigin::UntrustedRawWire
        );
        assert_eq!(raw_info.tab_id.as_deref(), Some(trusted_tab_id.as_str()));
        let trusted_managed = state.get_managed(trusted_info.id).expect("trusted managed");
        let raw_managed = state.get_managed(raw_info.id).expect("raw managed");
        assert_eq!(
            raw_managed.binding.profile_id, trusted_managed.binding.profile_id,
            "collision test must share the exact same profile_id"
        );
        assert!(
            trusted_managed.transport.terminal().exit_status().is_none()
                && raw_managed.transport.terminal().exit_status().is_none(),
            "both trusted and colliding raw sessions must be alive"
        );
        let binding = crate::loops::LoopBinding {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            tab_id: trusted_tab_id.clone(),
            conversation_id: "conv-trusted-same-id".to_owned(),
        };
        let finder_picked = state.find_unique_session_by_binding(&binding).map(|s| s.id);
        let raw_typed_before = raw_managed.transport.terminal().test_input_typed();

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &trusted_tab_id,
            "conv-trusted-same-id",
            "same-id-trusted",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let port = state.loop_tab_port(trusted_info.id).expect("trusted port");
        let seq_after = port.observe().report_seq;
        let raw_typed_after = raw_managed.transport.terminal().test_input_typed();
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        drop(client);
        state.shutdown();
        drop(server);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            finder_picked,
            Some(trusted_info.id),
            "find_unique_session_by_binding must select the TrustedDirect session and ignore UntrustedRawWire"
        );
        assert_eq!(
            delivered, 1,
            "untrusted raw SpawnSession with colliding tab_id must not interfere with trusted direct loop"
        );
        assert!(
            seq_after > before.report_seq,
            "trusted direct session must receive the scheduled Enter"
        );
        assert_eq!(
            raw_typed_after, raw_typed_before,
            "colliding raw session must receive zero paste/Enter bytes"
        );
    }

    fn run_unverified_set_auto_nudge_case(label: &str, with_spectator: bool) {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir(label);
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let server = DaemonServer::start_with_state(dir.join("rpc.sock"), Arc::clone(&state))
            .expect("start private DaemonServer");
        let client = crate::daemon_client::DaemonClient::connect(server.socket_path())
            .expect("connect private DaemonClient");

        // `spawn_empty_claude_tui_in_daemon` already called `apply_asking_snapshot(Some(&[]))`,
        // so explicitly establish the `Unverifiable` precondition first.
        state.set_loop_question_state(info.id, QuestionState::Unverifiable);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-unverified-q".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        assert_eq!(
            port.observe().question,
            QuestionState::Unverifiable,
            "precondition: session question state must be Unverifiable"
        );

        let _spectator = with_spectator.then(|| {
            client
                .open_subscription()
                .expect("raw wire spectator subscription")
        });

        let saw_cfg = Arc::new(AtomicBool::new(false));
        let saw_cfg_cb = Arc::clone(&saw_cfg);
        state.add_event_listener(Arc::new(move |ev| {
            if matches!(ev, DaemonEvent::AutoNudgeConfigChanged { .. }) {
                saw_cfg_cb.store(true, Ordering::Release);
            }
        }));

        // Unverified raw wire SetAutoNudge must preserve existing auto-nudge config
        // behavior without unlocking the loop question gate.
        client
            .set_auto_nudge(Some(false), vec![])
            .expect("set_auto_nudge over private wire");
        assert!(
            saw_cfg.load(Ordering::Acquire),
            "existing SetAutoNudge config event must still fire"
        );

        let q_after_rpc = port.observe().question;
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-unverified-q",
            label,
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        let typed_before = managed.transport.terminal().test_input_typed();
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let seq_after = port.observe().report_seq;
        let typed_after = managed.transport.terminal().test_input_typed();
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        drop(_spectator);
        drop(client);
        state.shutdown();
        drop(server);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            q_after_rpc,
            QuestionState::Unverifiable,
            "unverified wire SetAutoNudge (with_spectator={with_spectator}) must not flip loop QuestionState::Unverifiable to None"
        );
        assert_eq!(
            delivered, 0,
            "due loop must not deliver when only unverified SetAutoNudge sent empty asking (with_spectator={with_spectator})"
        );
        assert_eq!(typed_after, typed_before);
        assert_eq!(seq_after, before.report_seq);
    }

    #[test]
    fn unverified_set_auto_nudge_cannot_clear_loop_question_state_to_deliverable() {
        run_unverified_set_auto_nudge_case("trust-auto-nudge", false);
    }

    #[test]
    fn unverified_set_auto_nudge_with_raw_spectator_cannot_clear_loop_question_state_to_deliverable(
    ) {
        run_unverified_set_auto_nudge_case("trust-auto-nudge-spec", true);
    }

    #[test]
    fn last_trusted_subscriber_disconnect_with_raw_spectator_fails_closed() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("trust-sub-drop");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let server = DaemonServer::start_with_state(dir.join("rpc.sock"), Arc::clone(&state))
            .expect("start private DaemonServer");
        let client = crate::daemon_client::DaemonClient::connect(server.socket_path())
            .expect("connect private DaemonClient");
        let managed = state.get_managed(info.id).expect("managed");
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-sub-drop".to_owned()))),
        );

        // One trusted in-process window subscriber PLUS one unverified raw wire spectator.
        let trusted_sub = state.register_subscriber();
        let _spectator = client
            .open_subscription()
            .expect("raw wire spectator subscription");

        state.apply_asking_snapshot(Some(&[]));
        let port = state.loop_tab_port(info.id).expect("port");
        assert_eq!(port.observe().question, QuestionState::None);

        // Remove the sole trusted source while the raw wire spectator remains connected.
        state.remove_subscriber(&trusted_sub);

        let q_after_drop = port.observe().question;
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-sub-drop",
            "sub-drop",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        let typed_before = managed.transport.terminal().test_input_typed();
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let seq_after = port.observe().report_seq;
        let typed_after = managed.transport.terminal().test_input_typed();
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        drop(_spectator);
        drop(client);
        state.shutdown();
        drop(server);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            q_after_drop,
            QuestionState::Unverifiable,
            "removing the sole trusted subscriber must fail closed even while a raw wire spectator remains"
        );
        assert_eq!(
            delivered, 0,
            "due loop must not deliver after the sole trusted window disconnects"
        );
        assert_eq!(typed_after, typed_before);
        assert_eq!(seq_after, before.report_seq);
    }

    #[test]
    fn trusted_direct_with_confirmed_clear_question_state_delivers_control() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("trust-ctrl");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        assert_eq!(
            state.get_managed(info.id).expect("trusted").origin,
            SessionOrigin::TrustedDirect
        );
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-trusted-ctrl".to_owned()))),
        );

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-trusted-ctrl",
            "trusted-ctrl",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let port = state.loop_tab_port(info.id).expect("port");
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(delivered, 1, "trusted direct control must deliver once");
        assert!(seq_after > before.report_seq);
    }

    struct StopRaceClock {
        now_ms: AtomicU64,
        arm_block: AtomicBool,
        entered: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl StopRaceClock {
        fn new(
            initial_ms: u64,
            entered: std::sync::mpsc::SyncSender<()>,
            release: std::sync::mpsc::Receiver<()>,
        ) -> Self {
            Self {
                now_ms: AtomicU64::new(initial_ms),
                arm_block: AtomicBool::new(false),
                entered: Mutex::new(Some(entered)),
                release: Mutex::new(Some(release)),
            }
        }

        fn set_ms(&self, ms: u64) {
            self.now_ms.store(ms, Ordering::Release);
        }

        fn arm_next_block(&self) {
            self.arm_block.store(true, Ordering::Release);
        }
    }

    impl crate::loops::LoopClock for StopRaceClock {
        fn now_ms(&self) -> u64 {
            if self.arm_block.swap(false, Ordering::AcqRel) {
                let tx = {
                    self.entered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                };
                if let Some(tx) = tx {
                    let _ = tx.try_send(());
                }
                let rx = {
                    self.release
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                };
                if let Some(rx) = rx {
                    let _ = rx.recv_timeout(Duration::from_secs(3));
                }
            }
            self.now_ms.load(Ordering::Acquire)
        }
    }

    struct PauseNthSaveStore {
        inner: Arc<crate::loops::FileLoopStore>,
        save_calls: AtomicUsize,
        pause_on: usize,
        paused_save_ok: AtomicBool,
        paused_saw_in_flight: AtomicBool,
        entered: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl PauseNthSaveStore {
        fn new(
            inner: Arc<crate::loops::FileLoopStore>,
            pause_on: usize,
            entered: std::sync::mpsc::SyncSender<()>,
            release: std::sync::mpsc::Receiver<()>,
        ) -> Self {
            Self {
                inner,
                save_calls: AtomicUsize::new(0),
                pause_on,
                paused_save_ok: AtomicBool::new(false),
                paused_saw_in_flight: AtomicBool::new(false),
                entered: Mutex::new(Some(entered)),
                release: Mutex::new(Some(release)),
            }
        }
    }

    impl crate::loops::LoopStore for PauseNthSaveStore {
        fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
            self.inner.load()
        }

        fn save(
            &self,
            snapshot: &crate::loops::LoopSnapshot,
        ) -> Result<(), crate::loops::LoopError> {
            use crate::loops::AttemptOutcome;
            let n = self.save_calls.fetch_add(1, Ordering::AcqRel) + 1;
            let has_in_flight = snapshot.records.iter().any(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::InFlight)
            });
            let res = self.inner.save(snapshot);
            if n == self.pause_on {
                self.paused_save_ok.store(res.is_ok(), Ordering::Release);
                self.paused_saw_in_flight
                    .store(has_in_flight, Ordering::Release);
                let tx = {
                    self.entered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                };
                if let Some(tx) = tx {
                    let _ = tx.try_send(());
                }
                let rx = {
                    self.release
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                };
                if let Some(rx) = rx {
                    let _ = rx.recv_timeout(Duration::from_secs(3));
                }
            }
            res
        }
    }

    #[test]
    fn scheduler_stop_during_clock_now_starts_no_paste_or_enter() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("stop-race-clock");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-stop-clock".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-stop-clock",
            "stop-clock",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let clock = Arc::new(StopRaceClock::new(0, entered_tx, release_rx));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(
            handle.wait_until_parked(Duration::from_secs(2)),
            "scheduler must park before arming clock barrier"
        );

        let typed_before = managed.transport.terminal().test_input_typed();
        {
            // Acquire `wake_state` first to prove the CV wait released it, then
            // arm the clock barrier and wake inside the same lock so the very
            // next `clock.now_ms()` is the top-of-cycle call (not holding `wake_state`).
            let mut ws = handle
                .shared
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            clock.set_ms(60_000);
            clock.arm_next_block();
            ws.gen = ws.gen.wrapping_add(1);
            handle.shared.cv.notify_all();
        }
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker must pause inside clock.now_ms()");

        handle.shared.signal_stop();
        assert!(handle.shared.is_stopped());
        assert!(!state.hello_info().supports_loop_gate);
        let _ = release_tx.try_send(());
        handle.stop_and_join();

        let delivered = delivered_count_in_store(&store, &loop_id);
        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            delivered, 0,
            "stop signaled during clock.now_ms() must not deliver"
        );
        assert_eq!(
            typed_after, typed_before,
            "stop signaled during clock.now_ms() must start zero paste/Enter"
        );
        assert_eq!(seq_after, before.report_seq);
        assert!(lock_free, "delivery lock must be released after stop");
    }

    #[test]
    fn scheduler_stop_after_in_flight_save_before_paste_sends_zero_bytes() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("stop-race-inflight");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-stop-inflight".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-stop-inflight",
            "stop-inflight",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        // Save #1 is initial `InFlight` intent BEFORE paste.
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            1,
            entered_tx,
            release_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        let typed_before = managed.transport.terminal().test_input_typed();
        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause after InFlight save #1 before paste");

        let save_ok = paused_store.paused_save_ok.load(Ordering::Acquire);
        let saw_in_flight = paused_store.paused_saw_in_flight.load(Ordering::Acquire);
        handle.shared.signal_stop();
        assert!(handle.shared.is_stopped());
        assert!(!state.hello_info().supports_loop_gate);
        let _ = release_tx.try_send(());
        handle.stop_and_join();

        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let loaded = file_store.load().expect("reload after stop");
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(loaded.snapshot)
            .expect("recover snapshot after stop");
        let rec = recovered.get(&loop_id).expect("persisted loop");
        let delivered = rec
            .attempts
            .iter()
            .filter(|a| a.outcome == AttemptOutcome::Delivered)
            .count();
        let pending_review = rec.pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            save_ok && saw_in_flight,
            "save #1 must succeed with InFlight"
        );
        assert_eq!(delivered, 0);
        assert_eq!(
            typed_after, typed_before,
            "stop after InFlight save #1 before paste must send zero bytes"
        );
        assert_eq!(seq_after, before.report_seq);
        assert!(pending_review && next_wake.is_none());
        assert!(lock_free, "delivery lock must be released after stop");
    }

    #[test]
    fn scheduler_stop_during_pre_enter_intent_save_blocks_enter_and_holds_unknown() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("stop-race-pre-enter");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-stop-pre-enter".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-stop-pre-enter",
            "stop-pre-enter",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        // Save #1 is initial `InFlight` (before paste); save #2 is pre-Enter intent (after paste).
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            2,
            entered_tx,
            release_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause at pre-Enter intent save #2");

        let save_ok = paused_store.paused_save_ok.load(Ordering::Acquire);
        let saw_in_flight = paused_store.paused_saw_in_flight.load(Ordering::Acquire);
        let pasted_before_stop = port
            .pre_enter_observe("hello loop")
            .pasted_text_matches_verbatim;
        let typed_at_save2 = managed.transport.terminal().test_input_typed();
        let seq_before_stop = port.observe().report_seq;
        handle.shared.signal_stop();
        assert!(handle.shared.is_stopped());
        assert!(!state.hello_info().supports_loop_gate);
        let _ = release_tx.try_send(());
        handle.stop_and_join();

        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let raw_loaded = file_store.load().expect("reload raw snapshot after stop");
        let raw_has_unknown = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
            });
        let raw_delivered = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(raw_loaded.snapshot)
            .expect("recover snapshot after stop");
        let rec = recovered.get(&loop_id).expect("persisted loop");
        let has_unknown = rec
            .attempts
            .iter()
            .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash);
        let pending_review = rec.pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            save_ok && saw_in_flight,
            "save #2 must succeed with InFlight"
        );
        assert!(
            pasted_before_stop,
            "precondition: paste must already be echoed before pre-Enter intent save #2"
        );
        assert_eq!(seq_before_stop, before.report_seq);
        assert_eq!(
            typed_after, typed_at_save2,
            "stop signaled before Enter must write ZERO Enter bytes (raw seq/ends_line unchanged)"
        );
        assert_eq!(
            raw_delivered, 0,
            "stop signaled before Enter must not persist Delivered"
        );
        assert!(
            raw_has_unknown,
            "graceful stop after paste must persist UnknownAfterCrash directly before restart"
        );
        assert_eq!(
            seq_after, before.report_seq,
            "stop signaled before Enter must send ZERO Enter"
        );
        assert!(
            has_unknown && pending_review,
            "paste completed before stop must recover as UnknownAfterCrash + pending_review"
        );
        assert_eq!(
            next_wake, None,
            "recovered UnknownAfterCrash loop must not auto-resend on restart"
        );
        assert!(lock_free, "delivery lock must be released after stop");
    }

    #[test]
    fn scheduler_stop_while_guarded_paste_queued_prevents_write_to_terminal() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("stop-race-queued");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-stop-queued".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-stop-queued",
            "stop-queued",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let saw_span = Arc::new(AtomicBool::new(false));
        let saw_span_cb = Arc::clone(&saw_span);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_span_cb.store(true, Ordering::Release);
            }
            let _ = entered_tx.try_send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before = term.test_input_typed();
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("guarded paste must reach before_master_write_hook");

        handle.shared.signal_stop();
        assert!(handle.shared.is_stopped());
        assert!(!state.hello_info().supports_loop_gate);
        let _ = release_tx.try_send(());
        handle.stop_and_join();

        let delivered = delivered_count_in_store(&store, &loop_id);
        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_bytes = saw_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            saw_span.load(Ordering::Acquire),
            "guarded paste span must be queued inside before_master_write_hook"
        );
        assert_eq!(
            queued_bytes, b"\x1b[200~hello loop\x1b[201~",
            "queued bytes inside hook must be exact bracketed paste"
        );
        assert_eq!(
            delivered, 0,
            "stop signaled while guarded paste is queued must not deliver"
        );
        assert_eq!(
            typed_after, typed_before,
            "queued guarded paste must not be written to terminal after scheduler stop"
        );
        assert_eq!(seq_after, before.report_seq);
        assert!(lock_free, "delivery lock must be released after stop");
    }

    #[test]
    fn scheduler_stop_while_guarded_enter_queued_never_sends_cr() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("stop-race-queued-cr");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-stop-queued-cr".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-stop-queued-cr",
            "stop-queued-cr",
            60_000,
        );

        let (save2_tx, save2_rx) = std::sync::mpsc::sync_channel(1);
        let (save2_rel_tx, save2_rel_rx) = std::sync::mpsc::sync_channel(1);
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            2,
            save2_tx,
            save2_rel_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        save2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause at pre-Enter save #2");

        let (cr_entered_tx, cr_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (cr_rel_tx, cr_rel_rx) = std::sync::mpsc::sync_channel(1);
        let saw_cr_span = Arc::new(AtomicBool::new(false));
        let saw_cr_span_cb = Arc::clone(&saw_cr_span);
        let saw_cr = Arc::new(Mutex::new(Vec::new()));
        let saw_cr_cb = Arc::clone(&saw_cr);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_cr_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_cr_span_cb.store(true, Ordering::Release);
            }
            let _ = cr_entered_tx.try_send(());
            let _ = cr_rel_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before_cr = term.test_input_typed();
        let _ = save2_rel_tx.try_send(());
        cr_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued CR must reach before_master_write_hook");

        handle.shared.signal_stop();
        assert!(handle.shared.is_stopped());
        assert!(!state.hello_info().supports_loop_gate);
        let _ = cr_rel_tx.try_send(());
        handle.stop_and_join();

        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_cr = saw_cr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let raw_loaded = file_store
            .load()
            .expect("reload snapshot after queued CR stop");
        let raw_delivered = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let raw_has_unknown = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(raw_loaded.snapshot)
            .expect("recover snapshot after queued CR stop");
        let pending_review = recovered.get(&loop_id).expect("loop").pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_cr_span.load(Ordering::Acquire));
        assert_eq!(
            queued_cr, b"\r",
            "queued bytes inside Enter hook must be exact CR"
        );
        assert_eq!(
            typed_after, typed_before_cr,
            "queued CR must never be written to terminal after scheduler stop"
        );
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(raw_delivered, 0);
        assert!(raw_has_unknown && pending_review && next_wake.is_none());
        assert!(lock_free, "delivery lock must be released after stop");
    }

    #[test]
    fn scheduler_without_stop_still_delivers_control() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("stop-race-ctrl");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-stop-ctrl".to_owned()))),
        );
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-stop-ctrl",
            "stop-ctrl",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let port = state.loop_tab_port(info.id).expect("port");
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(delivered, 1, "control without stop must deliver once");
        assert!(seq_after > before.report_seq);
    }

    fn spawn_draft_clear_responder_in_daemon(
        state: &Arc<DaemonState>,
        clear_sentinel: &Path,
        allow_echo: &Path,
        conv_id: &'static str,
    ) -> (SessionInfo, crate::loops::TabObservation) {
        use crate::loops::{BoxState, LoopTabPort, QuestionState};

        let edge = "─".repeat(80);
        let sentinel = clear_sentinel.to_string_lossy();
        let allow_echo_s = allow_echo.to_string_lossy();
        // Start Done with a visible draft (`my draft`), wait for `clear_sentinel`
        // (max ~5s), then redraw the box empty with ZERO new OSC 7501 status report.
        // After exact 22-byte bracketed paste, wait for `allow_echo` (max ~5s) before
        // echoing or reading exact 0x0d Enter so the test can deterministically observe
        // `BoxState::Empty` and unchanged `report_seq` first.
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ my draft\\r\\n%s\\r\\nready\\033[2;11H' '{edge}' '{edge}'; \
             i=0; while [ ! -f '{sentinel}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done; \
             if [ -f '{sentinel}' ]; then \
               printf '\\033[2;1H\\033[K❯ \\033[2;3H'; \
             fi; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               j=0; while [ ! -f '{allow_echo_s}' ] && [ $j -lt 500 ]; do sleep 0.01; j=$((j+1)); done; \
               if [ -f '{allow_echo_s}' ]; then \
                 printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
               else \
                 printf '\\033[2;1H\\033[K❯ ECHO_GATE_TIMEOUT\\033[2;20H'; \
               fi; \
             else \
               printf '\\033[2;1H\\033[K❯ PASTE_MISMATCH\\033[2;17H'; \
             fi; \
             cr=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$cr\" = '0d' ]; then \
               printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[2;3H'; \
             fi; \
             exec /bin/cat"
        );
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg",
            "rusterm-shell",
            &inner,
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn draft-clear responder");
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| Some(conv_id.to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let deadline = Instant::now() + Duration::from_secs(3);
        let before = loop {
            let obs = port.observe();
            if obs.live_job.is_some()
                && obs.bracketed_paste
                && obs.status == Some(crate::loops::AgentStatus::Done)
                && matches!(obs.box_state, BoxState::Draft(ref t) if t == "my draft")
            {
                break obs;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for draft-clear responder ready (box={:?}, status={:?}, live={:?})",
                obs.box_state,
                obs.status,
                obs.live_job
            );
            thread::sleep(Duration::from_millis(10));
        };
        (info, before)
    }

    fn assert_parked_wait_snapshot(store: &crate::loops::FileLoopStore, loop_id: &str) {
        use crate::loops::LoopStore;

        let loaded = store.load().expect("load parked wait snapshot");
        let rec = loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .expect("seeded loop record");
        assert!(
            rec.waiting_reason.is_some(),
            "parked loop must persist waiting_reason"
        );
        assert_eq!(rec.next_due_ms, 60_000, "original due_ms must be preserved");
        assert_eq!(rec.missed_count, 1, "due wait must record missed_count=1");
        assert!(
            rec.attempts.is_empty(),
            "wait state must persist zero delivery attempts"
        );
    }

    fn run_draft_clear_case(label: &str, manual_wake: bool) {
        use crate::loops::{BoxState, FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir(label);
        let sentinel = dir.join("clear-draft");
        let allow_echo = dir.join("allow-echo");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) = spawn_draft_clear_responder_in_daemon(
            &state,
            &sentinel,
            &allow_echo,
            "conv-draft-clear",
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-draft-clear",
            label,
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        assert_parked_wait_snapshot(&store, &loop_id);

        // Must stay parked without busy-spinning while draft blocks delivery.
        let w_parked = handle.wake_count();
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            handle.wake_count(),
            w_parked,
            "scheduler must not busy-spin while waiting for draft clear"
        );
        assert_eq!(port.observe().report_seq, before.report_seq);

        // Trigger genuine PTY redraw clearing the draft (NO new OSC report).
        // `allow_echo` stays absent until Empty and unchanged `report_seq` are verified.
        fs::write(&sentinel, b"1").expect("write clear-draft sentinel");
        let clear_dl = Instant::now() + Duration::from_secs(2);
        while !matches!(port.observe().box_state, BoxState::Empty) {
            assert!(
                Instant::now() < clear_dl,
                "timed out waiting for draft to clear via PTY redraw"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "redraw clearing draft must not emit a new OSC status report"
        );
        fs::write(&allow_echo, b"1").expect("release echo gate");

        if manual_wake {
            handle.wake();
        }
        let deliver_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().report_seq == before.report_seq && Instant::now() < deliver_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&sentinel);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            delivered, 1,
            "scheduler must wake and deliver once when draft clears via redraw (manual_wake={manual_wake})"
        );
        assert!(
            seq_after > before.report_seq,
            "delivered loop must advance report_seq with one Enter (manual_wake={manual_wake})"
        );
    }

    #[test]
    fn scheduler_wakes_and_delivers_once_when_draft_clears_via_redraw_without_osc() {
        run_draft_clear_case("park-draft-auto", false);
    }

    #[test]
    fn scheduler_draft_clear_control_with_manual_wake_delivers_once() {
        run_draft_clear_case("park-draft-ctrl", true);
    }

    #[test]
    fn scheduler_wakes_and_delivers_once_when_half_line_clears_via_human_enter_without_osc() {
        use crate::loops::{AgentStatus, BoxState, FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("park-half-line");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_echo = dir.join("allow-echo");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) = spawn_human_turn_responder_with_echo_gate(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            Some(&allow_echo),
            "conv-half-line",
        );
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );
        let port = state.loop_tab_port(info.id).expect("port");

        // Send partial human key `x` so `user_half_written() == true` (`BoxState::HalfLine`).
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x"),
            DaemonResponse::Ok
        ));
        assert!(
            matches!(port.observe().box_state, BoxState::HalfLine),
            "precondition: partial human key must put box in HalfLine"
        );

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-half-line",
            "park-half-line",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        assert_parked_wait_snapshot(&store, &loop_id);

        let w_parked = handle.wake_count();
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            handle.wake_count(),
            w_parked,
            "scheduler must not busy-spin while waiting on HalfLine"
        );
        assert_eq!(port.observe().report_seq, before.report_seq);

        // Clear half-line with real human Enter (NO new OSC report, NO manual wake).
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        let human_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() {
            assert!(
                Instant::now() < human_dl,
                "timed out waiting for responder to confirm exact 780d human input"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(port.observe().box_state, BoxState::Empty),
            "human Enter must clear HalfLine to Empty"
        );
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "human Enter clearing HalfLine must not emit a new OSC status report"
        );

        // §2 contract: clearing HalfLine via human Enter wakes the scheduler
        // WITHOUT manual wake, yet does NOT prove the human turn completed —
        // zero early paste and zero delivery are permitted under stale Done.
        // Keep `allow_echo` absent until early-paste evidence is captured.
        let wake_dl = Instant::now() + Duration::from_secs(2);
        while handle.wake_count() == w_parked && Instant::now() < wake_dl {
            thread::sleep(Duration::from_millis(5));
        }
        let woke_on_clear = handle.wake_count() > w_parked;
        let parked_on_clear = handle.wait_until_parked(Duration::from_secs(2));
        let early_paste = loop_paste_seen.exists() || term.test_guard_span_count() > 0;
        let rx_on_stale = fs::read(&rx_log).unwrap_or_default();
        let delivered_on_stale = delivered_count_in_store(&store, &loop_id);
        fs::write(&allow_echo, b"1").expect("release echo gate");

        // Now emit real same-job Working -> Done and verify exactly one delivery.
        fs::write(&allow_working, b"1").expect("allow working");
        let work_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().status != Some(AgentStatus::Working) && Instant::now() < work_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let working_obs = port.observe();
        let parked_during_work = handle.wait_until_parked(Duration::from_secs(2));
        let delivered_during_work = delivered_count_in_store(&store, &loop_id);

        fs::write(&allow_done, b"1").expect("allow done");
        let deliver_dl = Instant::now() + Duration::from_secs(2);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < deliver_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            woke_on_clear,
            "human Enter clearing HalfLine must wake scheduler without manual wake or OSC"
        );
        assert!(parked_on_clear);
        assert!(
            !early_paste
                && !rx_on_stale
                    .windows(22)
                    .any(|w| w == b"\x1b[200~hello loop\x1b[201~"),
            "human Enter clearing HalfLine under stale Done must NOT paste early (rx={rx_on_stale:?})"
        );
        assert_eq!(
            delivered_on_stale, 0,
            "human Enter clearing HalfLine under stale Done must NOT deliver before completion"
        );
        assert_eq!(working_obs.status, Some(AgentStatus::Working));
        assert!(working_obs.report_seq > before.report_seq);
        assert!(parked_during_work);
        assert_eq!(delivered_during_work, 0);
        assert_eq!(
            delivered, 1,
            "scheduler must deliver once after same-job Working -> Done following human Enter"
        );
        assert!(seq_after > working_obs.report_seq);
        assert!(seq_after > before.report_seq);
    }

    #[test]
    fn scheduler_waiting_on_draft_ignores_unrelated_tab_pty_output_burst() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("park-burst-other");
        let clear_sentinel = dir.join("clear-draft");
        let allow_echo = dir.join("allow-echo");
        let burst_sentinel = dir.join("go-burst");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());

        let (target_info, before) = spawn_draft_clear_responder_in_daemon(
            &state,
            &clear_sentinel,
            &allow_echo,
            "conv-draft-other",
        );
        let target_port = state.loop_tab_port(target_info.id).expect("target port");

        let script = format!(
            "while [ ! -f '{}' ]; do sleep 0.01; done; \
             i=0; while [ $i -lt 20 ]; do echo line-$i; i=$((i+1)); done; \
             echo BURST_DONE; exec /bin/cat",
            burst_sentinel.to_string_lossy()
        );
        let mut other_opts = SpawnOptions::new("/bin/sh", "/tmp").args(["-c", &script]);
        other_opts.alone();
        let other_info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                other_opts,
                false,
            ))
            .expect("spawn unrelated burst tab");
        let other_term = Arc::clone(
            state
                .get_managed(other_info.id)
                .expect("other managed")
                .transport
                .terminal(),
        );

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-draft-other",
            "park-burst-other",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        assert_parked_wait_snapshot(&store, &loop_id);

        let w_parked = handle.wake_count();
        fs::write(&burst_sentinel, b"1").expect("trigger unrelated tab burst");
        let dl = Instant::now() + Duration::from_secs(2);
        while !other_term.snapshot().text().contains("BURST_DONE") {
            assert!(Instant::now() < dl, "timed out waiting for BURST_DONE");
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(100));
        let w_after = handle.wake_count();
        let seq_after = target_port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&burst_sentinel);
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&clear_sentinel);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            w_after, w_parked,
            "unrelated tab PTY output burst must not wake scheduler waiting on target tab"
        );
        assert_eq!(delivered, 0);
        assert_eq!(seq_after, before.report_seq);
    }

    #[test]
    fn scheduler_empty_or_paused_ignores_arbitrary_pty_output_bursts() {
        use crate::loops::{
            CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore, NewLoopSpec,
        };

        // Part A: empty store ignores a burst of ordinary PTY output.
        {
            let (dir, store_path) = alloc_private_loop_store_dir("park-burst-empty");
            let sentinel = dir.join("go-burst");
            let store = Arc::new(FileLoopStore::new(&store_path));
            let state = Arc::new(DaemonState::new());
            let script = format!(
                "while [ ! -f '{}' ]; do sleep 0.01; done; \
                 i=0; while [ $i -lt 20 ]; do echo line-$i; i=$((i+1)); done; \
                 echo BURST_DONE; exec /bin/cat",
                sentinel.to_string_lossy()
            );
            let mut opts = SpawnOptions::new("/bin/sh", "/tmp").args(["-c", &script]);
            opts.alone();
            let info = state
                .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts, false))
                .expect("spawn burst shell");
            let term = Arc::clone(state.get_managed(info.id).expect("m").transport.terminal());

            let clock = Arc::new(FakeLoopClock::new(0));
            let sched_store: Arc<dyn LoopStore> = store.clone();
            let handle = state.attach_loop_scheduler(sched_store, clock);
            assert!(handle.wait_until_parked(Duration::from_secs(2)));
            let w0 = handle.wake_count();

            fs::write(&sentinel, b"1").expect("trigger burst");
            let dl = Instant::now() + Duration::from_secs(2);
            while !term.snapshot().text().contains("BURST_DONE") {
                assert!(Instant::now() < dl, "timed out waiting for BURST_DONE");
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(100));
            let w1 = handle.wake_count();
            handle.stop_and_join();
            state.shutdown();
            let _ = fs::remove_file(&sentinel);
            let _ = fs::remove_file(&store_path);
            let _ = fs::remove_dir(&dir);

            assert_eq!(
                w1, w0,
                "empty scheduler must ignore arbitrary PTY output burst"
            );
        }

        // Part B: all-paused store ignores a burst of ordinary PTY output.
        {
            let (dir, store_path) = alloc_private_loop_store_dir("park-burst-paused");
            let sentinel = dir.join("go-burst");
            let store = Arc::new(FileLoopStore::new(&store_path));
            let state = Arc::new(DaemonState::new());
            let script = format!(
                "while [ ! -f '{}' ]; do sleep 0.01; done; \
                 i=0; while [ $i -lt 20 ]; do echo line-$i; i=$((i+1)); done; \
                 echo BURST_DONE; exec /bin/cat",
                sentinel.to_string_lossy()
            );
            let mut opts = SpawnOptions::new("/bin/sh", "/tmp").args(["-c", &script]);
            opts.alone();
            let info = state
                .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts, false))
                .expect("spawn burst shell paused");
            let term = Arc::clone(state.get_managed(info.id).expect("m").transport.terminal());
            let tab_id = info.tab_id.clone().expect("tab_id");
            let caller = CallerContext {
                channel: crate::instance_name().into(),
                profile: "default".into(),
                verified: true,
            };
            let mut seed = LoopEngine::new();
            let rec = seed
                .add(
                    &caller,
                    NewLoopSpec {
                        binding: LoopBinding {
                            channel: crate::instance_name().into(),
                            profile: "default".into(),
                            tab_id,
                            conversation_id: "conv-burst-paused".into(),
                        },
                        label: "burst-paused".into(),
                        prompt: "hello".into(),
                        interval_ms: 60_000,
                    },
                    0,
                )
                .expect("seed loop");
            seed.pause(&rec.id).expect("pause loop");
            store.save(&seed.snapshot()).expect("persist paused loop");

            let clock = Arc::new(FakeLoopClock::new(0));
            let sched_store: Arc<dyn LoopStore> = store.clone();
            let handle = state.attach_loop_scheduler(sched_store, clock);
            assert!(handle.wait_until_parked(Duration::from_secs(2)));
            let w0 = handle.wake_count();

            fs::write(&sentinel, b"1").expect("trigger burst");
            let dl = Instant::now() + Duration::from_secs(2);
            while !term.snapshot().text().contains("BURST_DONE") {
                assert!(Instant::now() < dl, "timed out waiting for BURST_DONE");
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(100));
            let w1 = handle.wake_count();
            handle.stop_and_join();
            state.shutdown();
            let _ = fs::remove_file(&sentinel);
            let _ = fs::remove_file(&store_path);
            let _ = fs::remove_dir(&dir);

            assert_eq!(
                w1, w0,
                "all-paused scheduler must ignore arbitrary PTY output burst"
            );
        }
    }

    #[test]
    fn scheduler_wakes_waiting_loop_on_draft_clear_even_when_sibling_old_conv_stops() {
        use crate::loops::{
            AttemptOutcome, BoxState, CallerContext, FileLoopStore, LoopBinding, LoopEngine,
            LoopStore, LoopTabPort, NewLoopSpec,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("park-mixed-stop-wait");
        let sentinel = dir.join("clear-draft");
        let allow_echo = dir.join("allow-echo");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) =
            spawn_draft_clear_responder_in_daemon(&state, &sentinel, &allow_echo, "conv-new");
        let port = state.loop_tab_port(info.id).expect("port");

        // Seed TWO due loops on the same tab:
        // 1. Old conversation -> hits `GateDecision::Stop`.
        // 2. Live conversation -> hits `GateDecision::Wait` on draft `my draft`.
        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let old_rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-old".to_owned(),
                    },
                    label: "old-conv".to_owned(),
                    prompt: "stale loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed old-conv loop");
        let new_rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-new".to_owned(),
                    },
                    label: "new-conv".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed new-conv loop");
        let old_id = old_rec.id;
        let new_id = new_rec.id;
        store
            .save(&seed.snapshot())
            .expect("persist both due loops");

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        // Verify persisted wait metadata for the surviving loop while parked.
        let parked = store.load().expect("load parked mixed snapshot");
        let new_parked = parked
            .snapshot
            .records
            .iter()
            .find(|r| r.id == new_id)
            .expect("surviving new-conv record");
        assert_eq!(
            new_parked.waiting_reason.as_deref(),
            Some("等你清空輸入"),
            "surviving loop must persist exact waiting_reason"
        );
        assert_eq!(new_parked.next_due_ms, 60_000);
        assert_eq!(
            new_parked.orig_due_ms,
            Some(60_000),
            "surviving loop must preserve orig_due_ms=60000"
        );
        assert_eq!(new_parked.missed_count, 1);
        assert!(new_parked.attempts.is_empty());

        let old_parked = parked
            .snapshot
            .records
            .iter()
            .find(|r| r.id == old_id)
            .expect("old-conv record must still exist as stopped");
        assert!(
            old_parked.paused_individual,
            "old-conv sibling must be paused_individual"
        );
        assert_eq!(
            old_parked.waiting_reason.as_deref(),
            Some("分頁對話已變更"),
            "old-conv sibling must record exact waiting_reason"
        );
        assert_eq!(
            old_parked.attempts.len(),
            1,
            "old-conv sibling must persist exactly 1 Stopped attempt"
        );
        assert_eq!(old_parked.attempts[0].outcome, AttemptOutcome::Stopped);
        assert!(
            old_parked
                .attempts
                .iter()
                .all(|a| a.outcome != AttemptOutcome::Delivered),
            "old-conv sibling must never have Delivered"
        );

        // Trigger draft clear via PTY redraw (NO new OSC, NO manual wake).
        fs::write(&sentinel, b"1").expect("write clear-draft sentinel");
        let clear_dl = Instant::now() + Duration::from_secs(2);
        while !matches!(port.observe().box_state, BoxState::Empty) {
            assert!(
                Instant::now() < clear_dl,
                "timed out waiting for draft clear"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "draft clear redraw must not emit a new OSC status report"
        );
        fs::write(&allow_echo, b"1").expect("release echo gate");

        let deliver_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().report_seq == before.report_seq && Instant::now() < deliver_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let final_snap = store.load().expect("reload final mixed snapshot").snapshot;
        let new_delivered = final_snap
            .records
            .iter()
            .find(|r| r.id == new_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let old_delivered = final_snap
            .records
            .iter()
            .find(|r| r.id == old_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        state.shutdown();
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&sentinel);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(old_delivered, 0, "old-conv loop must never deliver");
        assert_eq!(
            new_delivered, 1,
            "sibling GateDecision::Stop must not suppress input-clear watch for waiting live-conv loop"
        );
        assert!(seq_after > before.report_seq);
    }

    #[test]
    fn scheduler_wakes_and_delivers_once_when_buffered_human_enter_replays_on_lock_drop() {
        use crate::loops::{AgentStatus, BoxState, FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("park-replay-cr");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_echo = dir.join("allow-echo");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) = spawn_human_turn_responder_with_echo_gate(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            Some(&allow_echo),
            "conv-replay-cr",
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");

        // Form a real HalfLine before parking the due loop.
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x"),
            DaemonResponse::Ok
        ));
        assert!(matches!(port.observe().box_state, BoxState::HalfLine));

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-replay-cr",
            "park-replay-cr",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let parked = store.load().expect("load parked replay-cr snapshot");
        let parked_rec = parked
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .expect("parked loop");
        assert_eq!(
            parked_rec.waiting_reason.as_deref(),
            Some("偵測到未送出的半行輸入"),
            "held replay loop must persist exact waiting_reason"
        );
        assert_eq!(parked_rec.next_due_ms, 60_000);
        assert_eq!(parked_rec.orig_due_ms, Some(60_000));
        assert_eq!(parked_rec.missed_count, 1);
        assert!(parked_rec.attempts.is_empty());

        // Hold delivery lock while human Enter arrives -> buffered, half_written stays true.
        let guard = state
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire delivery lock");
        let seq_before_cr = managed.transport.user_input_seq();
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        assert_eq!(
            managed.transport.user_input_seq(),
            seq_before_cr + 1,
            "buffered human Enter must increment user_input_seq by exactly 1"
        );
        assert!(
            managed.transport.user_half_written(),
            "half_written must remain true while buffered CR awaits lock drop"
        );
        assert!(
            !human_received.exists(),
            "human-received marker must NOT exist before delivery lock is dropped"
        );

        let w_before_drop = handle.wake_count();
        // Drop guard to replay buffered CR (NO new OSC, NO clock move, NO manual wake).
        drop(guard);
        let human_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() {
            assert!(
                Instant::now() < human_dl,
                "timed out waiting for exact 780d after buffered CR replay"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            managed.transport.user_input_seq(),
            seq_before_cr + 1,
            "replaying buffered human CR must not double-count user_input_seq"
        );
        assert!(
            !managed.transport.user_half_written(),
            "replayed human CR must clear user_half_written"
        );
        assert!(matches!(port.observe().box_state, BoxState::Empty));
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "replayed human CR must not emit a new OSC status report"
        );

        // §2 contract: scheduler wakes and re-evaluates without OSC/manual wake,
        // yet keeps ZERO paste / ZERO delivery while the replayed human turn has
        // not yet completed on the same foreground job.
        let wake_dl = Instant::now() + Duration::from_secs(2);
        while handle.wake_count() == w_before_drop && Instant::now() < wake_dl {
            thread::sleep(Duration::from_millis(5));
        }
        let woke_on_replay = handle.wake_count() > w_before_drop;
        let parked_on_replay = handle.wait_until_parked(Duration::from_secs(2));
        let early_paste = loop_paste_seen.exists() || term.test_guard_span_count() > 0;
        let rx_on_stale = fs::read(&rx_log).unwrap_or_default();
        let delivered_on_stale = delivered_count_in_store(&store, &loop_id);
        fs::write(&allow_echo, b"1").expect("release echo gate");

        // Now emit real same-job Working -> Done and verify exactly one delivery.
        fs::write(&allow_working, b"1").expect("allow working");
        let work_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().status != Some(AgentStatus::Working) && Instant::now() < work_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let working_obs = port.observe();
        let parked_during_work = handle.wait_until_parked(Duration::from_secs(2));
        let delivered_during_work = delivered_count_in_store(&store, &loop_id);

        fs::write(&allow_done, b"1").expect("allow done");
        let deliver_dl = Instant::now() + Duration::from_secs(2);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < deliver_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            woke_on_replay,
            "replayed buffered human CR clearing HalfLine must wake scheduler without manual wake or OSC"
        );
        assert!(parked_on_replay);
        assert!(
            !early_paste
                && !rx_on_stale
                    .windows(22)
                    .any(|w| w == b"\x1b[200~hello loop\x1b[201~"),
            "replayed human CR under stale Done must NOT paste early (rx={rx_on_stale:?})"
        );
        assert_eq!(delivered_on_stale, 0);
        assert_eq!(working_obs.status, Some(AgentStatus::Working));
        assert!(working_obs.report_seq > before.report_seq);
        assert!(parked_during_work);
        assert_eq!(delivered_during_work, 0);
        assert_eq!(
            delivered, 1,
            "scheduler must wake and deliver once after buffered human CR replays on lock drop"
        );
        assert!(seq_after > working_obs.report_seq);
        assert!(seq_after > before.report_seq);
    }

    struct FailOnTargetedStopSaveStore {
        inner: Arc<crate::loops::FileLoopStore>,
        id_a: String,
        id_b: String,
        save_calls: AtomicUsize,
        fault_hit: AtomicBool,
    }

    impl FailOnTargetedStopSaveStore {
        fn new(inner: Arc<crate::loops::FileLoopStore>, id_a: String, id_b: String) -> Self {
            Self {
                inner,
                id_a,
                id_b,
                save_calls: AtomicUsize::new(0),
                fault_hit: AtomicBool::new(false),
            }
        }
    }

    impl crate::loops::LoopStore for FailOnTargetedStopSaveStore {
        fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
            self.inner.load()
        }

        fn save(
            &self,
            snapshot: &crate::loops::LoopSnapshot,
        ) -> Result<(), crate::loops::LoopError> {
            use crate::loops::AttemptOutcome;

            self.save_calls.fetch_add(1, Ordering::AcqRel);
            let a_matches = snapshot
                .records
                .iter()
                .find(|r| r.id == self.id_a)
                .is_some_and(|r| {
                    r.paused_individual
                        && r.waiting_reason.as_deref() == Some("分頁對話已變更")
                        && r.attempts.len() == 1
                        && r.attempts[0].outcome == AttemptOutcome::Stopped
                });
            let b_untouched = snapshot
                .records
                .iter()
                .find(|r| r.id == self.id_b)
                .is_some_and(|r| !r.paused_individual && r.attempts.is_empty());
            if a_matches && b_untouched && !self.fault_hit.swap(true, Ordering::AcqRel) {
                return Err(crate::loops::LoopError::StoreFailed(
                    "injected targeted stop save failure".into(),
                ));
            }
            self.inner.save(snapshot)
        }
    }

    #[test]
    fn scheduler_persists_stop_when_begin_delivery_reobserve_sees_conversation_change() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("gate-save-stop");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        // First observe (inside `on_tick`) sees the matching conversation -> Allow.
        // Second observe (inside `deliver_due_once`) sees a changed conversation -> Stop.
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                let n = calls_cb.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    Some("conv-gate-save".to_owned())
                } else {
                    Some("conv-changed".to_owned())
                }
            })),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-gate-save",
            "gate-save-stop",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        let typed_before = managed.transport.terminal().test_input_typed();
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let conv_calls_after_cycle = calls.load(Ordering::Acquire);
        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let loaded = store.load().expect("reload after begin_delivery Stop");
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(loaded.snapshot)
            .expect("recover snapshot");
        let rec = recovered.get(&loop_id).expect("persisted loop");
        let paused = rec.paused_individual;
        let reason = rec.waiting_reason.clone();
        let has_stopped = rec
            .attempts
            .iter()
            .any(|a| a.outcome == AttemptOutcome::Stopped);
        let delivered = rec
            .attempts
            .iter()
            .filter(|a| a.outcome == AttemptOutcome::Delivered)
            .count();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            conv_calls_after_cycle >= 2,
            "scheduler must call observe in both on_tick and begin_delivery (got {conv_calls_after_cycle})"
        );
        assert_eq!(
            typed_after, typed_before,
            "Stop on re-observe must send zero bytes"
        );
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(delivered, 0);
        assert!(
            paused && has_stopped && reason.as_deref() == Some("分頁對話已變更"),
            "Stop returned by begin_delivery must be persisted to disk (paused={paused}, stopped={has_stopped}, reason={reason:?})"
        );
    }

    #[test]
    fn scheduler_persists_wait_when_begin_delivery_reobserve_sees_question_open() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("gate-save-wait");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let weak_state = Arc::downgrade(&state);
        let target_id = info.id;
        // `ManagedLoopTabPort::observe()` reads `question_state` before calling
        // `conversation_producer`. Flipping `question_state` on call #0 lets
        // `on_tick` return Allow while `deliver_due_once`'s re-observe sees OpenHere -> Wait.
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                let n = calls_cb.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    if let Some(st) = weak_state.upgrade() {
                        if let Some(s) = st.get_managed(target_id) {
                            *s.question_state
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner) = QuestionState::OpenHere;
                        }
                    }
                }
                Some("conv-gate-wait".to_owned())
            })),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-gate-wait",
            "gate-save-wait",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        let typed_before = managed.transport.terminal().test_input_typed();
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let conv_calls_after_cycle = calls.load(Ordering::Acquire);
        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let loaded = store.load().expect("reload after begin_delivery Wait");
        let rec = loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .expect("persisted loop");
        let reason = rec.waiting_reason.clone();
        let orig_due = rec.orig_due_ms;
        let missed = rec.missed_count;
        let attempts_empty = rec.attempts.is_empty();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            conv_calls_after_cycle >= 2,
            "scheduler must call observe in both on_tick and begin_delivery (got {conv_calls_after_cycle})"
        );
        assert_eq!(
            typed_after, typed_before,
            "Wait on re-observe must send zero bytes"
        );
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(
            reason.as_deref(),
            Some("等待你回覆問題"),
            "Wait returned by begin_delivery must persist exact question reason"
        );
        assert_eq!(orig_due, Some(60_000));
        assert_eq!(missed, 1);
        assert!(attempts_empty);
    }

    fn spawn_working_sibling_b(
        state: &Arc<DaemonState>,
    ) -> (SessionInfo, crate::loops::TabObservation) {
        use crate::loops::QuestionState;

        let edge = "─".repeat(80);
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
             else \
               printf '\\033[2;1H\\033[K❯ PASTE_MISMATCH\\033[2;17H'; \
             fi; \
             cr=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$cr\" = '0d' ]; then \
               printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[2;3H'; \
             fi; \
             exec /bin/cat"
        );
        let mut opts_b = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg",
            "rusterm-shell",
            &inner,
        ]);
        opts_b.alone();
        let info_b = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                opts_b,
                false,
            ))
            .expect("spawn sibling b");
        let before_b = wait_for_responder_ready(state, &info_b, true);
        state.set_loop_question_state(info_b.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info_b.id,
            Some(Arc::new(|_job| Some("conv-save-fail-b".to_owned()))),
        );
        (info_b, before_b)
    }

    fn run_begin_delivery_stop_with_sibling_case(label: &str, inject_stop_save_fault: bool) {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            LoopTabPort, NewLoopSpec, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir(label);
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info_a, before_a) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info_a.id, QuestionState::None);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        state.set_loop_conversation_producer(
            info_a.id,
            Some(Arc::new(move |_job| {
                let n = calls_cb.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    Some("conv-save-fail-a".to_owned())
                } else {
                    Some("conv-save-fail-a-changed".to_owned())
                }
            })),
        );
        let managed_a = state.get_managed(info_a.id).expect("managed a");
        let port_a = state.loop_tab_port(info_a.id).expect("port a");

        let (info_b, before_b) = spawn_working_sibling_b(&state);
        let managed_b = state.get_managed(info_b.id).expect("managed b");
        let port_b = state.loop_tab_port(info_b.id).expect("port b");

        let caller = CallerContext {
            channel: before_a.channel.clone(),
            profile: before_a.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let rec_a = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before_a.channel.clone(),
                        profile: before_a.profile.clone(),
                        tab_id: before_a.tab_id.clone(),
                        conversation_id: "conv-save-fail-a".to_owned(),
                    },
                    label: "fail-a".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed a");
        let rec_b = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before_b.channel.clone(),
                        profile: before_b.profile.clone(),
                        tab_id: before_b.tab_id.clone(),
                        conversation_id: "conv-save-fail-b".to_owned(),
                    },
                    label: "fail-b".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("seed b");
        let id_a = rec_a.id;
        let id_b = rec_b.id;
        file_store
            .save(&seed.snapshot())
            .expect("persist seeded a and b");

        let clock = Arc::new(FakeLoopClock::new(0));
        let targeted_store = inject_stop_save_fault.then(|| {
            Arc::new(FailOnTargetedStopSaveStore::new(
                file_store.clone(),
                id_a.clone(),
                id_b.clone(),
            ))
        });
        let sched_store: Arc<dyn LoopStore> = match &targeted_store {
            Some(ts) => Arc::clone(ts) as Arc<dyn LoopStore>,
            None => file_store.clone() as Arc<dyn LoopStore>,
        };
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        let typed_a_before = managed_a.transport.terminal().test_input_typed();
        let typed_b_before = managed_b.transport.terminal().test_input_typed();
        clock.set_ms(60_000);
        handle.wake();

        if inject_stop_save_fault {
            let dl = Instant::now() + Duration::from_secs(2);
            while state.hello_info().supports_loop_gate && Instant::now() < dl {
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            let dl = Instant::now() + Duration::from_secs(2);
            while port_b.observe().report_seq == before_b.report_seq && Instant::now() < dl {
                thread::sleep(Duration::from_millis(10));
            }
        }

        let gate_after = state.hello_info().supports_loop_gate;
        let fault_hit = targeted_store
            .as_ref()
            .is_some_and(|ts| ts.fault_hit.load(Ordering::Acquire));
        let typed_a_after = managed_a.transport.terminal().test_input_typed();
        let typed_b_after = managed_b.transport.terminal().test_input_typed();
        let seq_a_after = port_a.observe().report_seq;
        let seq_b_after = port_b.observe().report_seq;
        handle.stop_and_join();

        let snap = file_store
            .load()
            .expect("reload after sibling run")
            .snapshot;
        let delivered_a = snap.records.iter().find(|r| r.id == id_a).map_or(0, |r| {
            r.attempts
                .iter()
                .filter(|a| a.outcome == AttemptOutcome::Delivered)
                .count()
        });
        let delivered_b = snap.records.iter().find(|r| r.id == id_b).map_or(0, |r| {
            r.attempts
                .iter()
                .filter(|a| a.outcome == AttemptOutcome::Delivered)
                .count()
        });
        let a_stopped = snap.records.iter().find(|r| r.id == id_a).is_some_and(|r| {
            r.paused_individual
                && r.waiting_reason.as_deref() == Some("分頁對話已變更")
                && r.attempts.len() == 1
                && r.attempts[0].outcome == AttemptOutcome::Stopped
        });
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(delivered_a, 0);
        assert_eq!(typed_a_after, typed_a_before);
        assert_eq!(seq_a_after, before_a.report_seq);
        if inject_stop_save_fault {
            assert!(
                fault_hit,
                "targeted stop save fault on A (with B untouched) must actually fire"
            );
            assert!(
                !gate_after,
                "save failure on begin_delivery Stop must immediately disable supports_loop_gate"
            );
            assert_eq!(delivered_b, 0);
            assert_eq!(typed_b_after, typed_b_before);
            assert_eq!(seq_b_after, before_b.report_seq);
        } else {
            assert!(a_stopped, "A must persist Stopped when save succeeds");
            assert_eq!(
                delivered_b, 1,
                "control without save fault must deliver sibling B once"
            );
            assert!(seq_b_after > before_b.report_seq);
        }
    }

    #[test]
    fn scheduler_save_failure_on_begin_delivery_stop_disables_gate_and_blocks_sibling() {
        run_begin_delivery_stop_with_sibling_case("gate-save-fail", true);
    }

    #[test]
    fn scheduler_begin_delivery_stop_without_save_fault_still_delivers_sibling_b() {
        run_begin_delivery_stop_with_sibling_case("gate-save-ctrl", false);
    }

    struct CountingSaveStore {
        inner: Arc<crate::loops::FileLoopStore>,
        save_calls: AtomicUsize,
    }

    impl CountingSaveStore {
        fn new(inner: Arc<crate::loops::FileLoopStore>) -> Self {
            Self {
                inner,
                save_calls: AtomicUsize::new(0),
            }
        }
    }

    impl crate::loops::LoopStore for CountingSaveStore {
        fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
            self.inner.load()
        }

        fn save(
            &self,
            snapshot: &crate::loops::LoopSnapshot,
        ) -> Result<(), crate::loops::LoopError> {
            self.save_calls.fetch_add(1, Ordering::AcqRel);
            self.inner.save(snapshot)
        }
    }

    struct ClearDraftOnWaitSaveStore {
        inner: Arc<crate::loops::FileLoopStore>,
        loop_id: String,
        clear_sentinel: PathBuf,
        weak_state: std::sync::Weak<DaemonState>,
        target_id: SessionId,
        clear_triggered: AtomicBool,
        clear_seen_after_save: AtomicBool,
    }

    impl crate::loops::LoopStore for ClearDraftOnWaitSaveStore {
        fn load(&self) -> Result<crate::loops::SnapshotLoadResult, crate::loops::LoopError> {
            self.inner.load()
        }

        fn save(
            &self,
            snapshot: &crate::loops::LoopSnapshot,
        ) -> Result<(), crate::loops::LoopError> {
            let res = self.inner.save(snapshot);
            if res.is_ok() {
                let is_wait = snapshot
                    .records
                    .iter()
                    .find(|r| r.id == self.loop_id)
                    .is_some_and(|r| {
                        !r.paused_individual
                            && !r.pending_review
                            && r.waiting_reason.as_deref() == Some("等你清空輸入")
                    });
                if is_wait
                    && !self.clear_triggered.swap(true, Ordering::AcqRel)
                    && fs::write(&self.clear_sentinel, b"1").is_ok()
                {
                    if let Some(st) = self.weak_state.upgrade() {
                        if let Some(session) = st.get_managed(self.target_id) {
                            let dl = Instant::now() + Duration::from_secs(2);
                            while Instant::now() < dl {
                                let empty = matches!(
                                    read_loop_input_box(&session).as_ref(),
                                    Some(b)
                                        if !b.menu
                                            && !b.shell
                                            && !b.cut
                                            && !b.stashed
                                            && matches!(
                                                b.content,
                                                crate::input_box::Content::Empty
                                            )
                                );
                                if empty {
                                    self.clear_seen_after_save.store(true, Ordering::Release);
                                    break;
                                }
                                thread::sleep(Duration::from_millis(5));
                            }
                        }
                    }
                }
            }
            res
        }
    }

    #[test]
    fn scheduler_second_observe_draft_clear_during_wait_save_wakes_and_delivers_once() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("gate-wake-draft");
        let show_draft = dir.join("show-draft");
        let clear_draft = dir.join("clear-draft");
        let allow_echo = dir.join("allow-echo");
        let show_s = show_draft.to_string_lossy();
        let clear_s = clear_draft.to_string_lossy();
        let allow_s = allow_echo.to_string_lossy();
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        let inner = format!(
            "stty -echo -icanon -isig -icrnl min 0 time 20 || {{ printf '\\033[2;1H\\033[K❯ STTY_FAILED\\033[2;14H'; exit 1; }}; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             i=0; while [ ! -f '{show_s}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done; \
             if [ -f '{show_s}' ]; then printf '\\033[2;1H\\033[K❯ my draft\\033[2;11H'; fi; \
             k=0; while [ ! -f '{clear_s}' ] && [ $k -lt 500 ]; do sleep 0.01; k=$((k+1)); done; \
             if [ -f '{clear_s}' ]; then printf '\\033[2;1H\\033[K❯ \\033[2;3H'; fi; \
             got=$(dd bs=1 count=22 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$got\" = '1b5b3230307e68656c6c6f206c6f6f701b5b3230317e' ]; then \
               j=0; while [ ! -f '{allow_s}' ] && [ $j -lt 500 ]; do sleep 0.01; j=$((j+1)); done; \
               if [ -f '{allow_s}' ]; then \
                 printf '\\033[2;1H\\033[K❯ hello loop\\033[2;13H'; \
               else \
                 printf '\\033[2;1H\\033[K❯ ECHO_GATE_TIMEOUT\\033[2;20H'; \
               fi; \
             else \
               printf '\\033[2;1H\\033[K❯ PASTE_MISMATCH\\033[2;17H'; \
             fi; \
             cr=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '[:space:]'); \
             if [ \"$cr\" = '0d' ]; then \
               printf '\\033]7501;state=working:app=claude-code\\007\\033[2;1H\\033[K❯ \\033[2;3H'; \
             fi; \
             exec /bin/cat"
        );
        let mut opts = SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-fg",
            "rusterm-shell",
            &inner,
        ]);
        opts.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts, false))
            .expect("spawn gate-wake responder");
        let before = wait_for_responder_ready(&state, &info, true);
        state.set_loop_question_state(info.id, QuestionState::None);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let show_write_ok = Arc::new(AtomicBool::new(false));
        let show_write_ok_cb = Arc::clone(&show_write_ok);
        let draft_seen = Arc::new(AtomicBool::new(false));
        let draft_seen_cb = Arc::clone(&draft_seen);
        let weak_state = Arc::downgrade(&state);
        let target_id = info.id;
        let show_cb = show_draft.clone();
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                let n = calls_cb.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    // Trigger draft redraw ONLY after `on_tick`'s observe already
                    // read Empty box, without calling `port.observe()` recursively.
                    if fs::write(&show_cb, b"1").is_ok() {
                        show_write_ok_cb.store(true, Ordering::Release);
                        if let Some(st) = weak_state.upgrade() {
                            if let Some(session) = st.get_managed(target_id) {
                                let dl = Instant::now() + Duration::from_secs(2);
                                while Instant::now() < dl {
                                    let has_draft = matches!(
                                        read_loop_input_box(&session).as_ref(),
                                        Some(b)
                                            if matches!(
                                                &b.content,
                                                crate::input_box::Content::Draft(t) if t == "my draft"
                                            )
                                    );
                                    if has_draft {
                                        draft_seen_cb.store(true, Ordering::Release);
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(5));
                                }
                            }
                        }
                    }
                }
                Some("conv-gate-wake".to_owned())
            })),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-gate-wake",
            "gate-wake-draft",
            60_000,
        );
        let hook_store = Arc::new(ClearDraftOnWaitSaveStore {
            inner: file_store.clone(),
            loop_id: loop_id.clone(),
            clear_sentinel: clear_draft.clone(),
            weak_state: Arc::downgrade(&state),
            target_id: info.id,
            clear_triggered: AtomicBool::new(false),
            clear_seen_after_save: AtomicBool::new(false),
        });
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&hook_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        let clear_dl = Instant::now() + Duration::from_secs(2);
        while !hook_store.clear_seen_after_save.load(Ordering::Acquire) && Instant::now() < clear_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        let conv_calls = calls.load(Ordering::Acquire);
        let show_ok = show_write_ok.load(Ordering::Acquire);
        let draft_ok = draft_seen.load(Ordering::Acquire);
        let clear_triggered = hook_store.clear_triggered.load(Ordering::Acquire);
        let clear_empty_ok = hook_store.clear_seen_after_save.load(Ordering::Acquire);
        assert_eq!(
            port.observe().report_seq,
            before.report_seq,
            "no new OSC report before allow-echo"
        );
        fs::write(&allow_echo, b"1").expect("release allow-echo");

        let deliver_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().report_seq == before.report_seq && Instant::now() < deliver_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&file_store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&clear_draft);
        let _ = fs::remove_file(&show_draft);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(show_ok, "show-draft sentinel write must succeed");
        assert!(
            draft_ok,
            "bounded poll inside producer must actually observe Draft('my draft') before second observe"
        );
        assert!(
            clear_triggered,
            "Wait save must persist '等你清空輸入' and trigger clear-draft before returning"
        );
        assert!(
            clear_empty_ok,
            "bounded poll after Wait save must actually observe Empty before returning Ok"
        );
        assert!(
            conv_calls >= 2,
            "must observe in both on_tick and begin_delivery (got {conv_calls})"
        );
        assert_eq!(
            delivered, 1,
            "draft cleared during Wait save must still wake scheduler and deliver once without new OSC"
        );
        assert!(seq_after > before.report_seq);
    }

    #[test]
    fn scheduler_second_observe_wait_across_skipped_intervals_persists_full_missed_count() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("gate-wake-missed");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let weak_state = Arc::downgrade(&state);
        let target_id = info.id;
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                let n = calls_cb.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    if let Some(st) = weak_state.upgrade() {
                        if let Some(s) = st.get_managed(target_id) {
                            *s.question_state
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner) = QuestionState::OpenHere;
                        }
                    }
                }
                Some("conv-gate-missed".to_owned())
            })),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-gate-missed",
            "gate-wake-missed",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        let typed_before = managed.transport.terminal().test_input_typed();
        // Jump from due=60_000 to now=300_000 -> (300_000 - 60_000)/60_000 + 1 == 5.
        run_due_cycle_and_assert_parked(&handle, &clock, 300_000);

        let conv_calls = calls.load(Ordering::Acquire);
        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let loaded = store.load().expect("reload missed snapshot");
        let rec = loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .expect("persisted loop");
        let reason = rec.waiting_reason.clone();
        let orig_due = rec.orig_due_ms;
        let missed = rec.missed_count;
        let attempts_empty = rec.attempts.is_empty();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(conv_calls >= 2);
        assert_eq!(typed_after, typed_before);
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(reason.as_deref(), Some("等待你回覆問題"));
        assert_eq!(orig_due, Some(60_000));
        assert_eq!(
            missed, 5,
            "second-observe Wait at now=300000 with due=60000/interval=60000 must persist missed_count=5"
        );
        assert!(attempts_empty);
    }

    #[test]
    fn scheduler_second_observe_identical_wait_skips_redundant_save() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("gate-wake-nosave");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::OpenHere);
        let arm_flip = Arc::new(AtomicBool::new(false));
        let arm_flip_cb = Arc::clone(&arm_flip);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let weak_state = Arc::downgrade(&state);
        let target_id = info.id;
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                if arm_flip_cb.load(Ordering::Acquire) {
                    let n = calls_cb.fetch_add(1, Ordering::AcqRel);
                    if n == 0 {
                        if let Some(st) = weak_state.upgrade() {
                            if let Some(s) = st.get_managed(target_id) {
                                *s.question_state
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner) =
                                    QuestionState::OpenHere;
                            }
                        }
                    }
                }
                Some("conv-gate-nosave".to_owned())
            })),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-gate-nosave",
            "gate-wake-nosave",
            60_000,
        );

        let counting_store = Arc::new(CountingSaveStore::new(file_store.clone()));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&counting_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        // Cycle 1: `on_tick` persists Wait ("等待你回覆問題", orig_due=60_000, missed=1).
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let saves_after_cycle1 = counting_store.save_calls.load(Ordering::Acquire);
        assert_eq!(
            saves_after_cycle1, 1,
            "cycle 1 must persist initial Wait once"
        );

        // Cycle 2: same clock=60_000; clear question so `on_tick` returns Allow,
        // while `conversation_producer` restores OpenHere so `begin_delivery` sees
        // the exact same Wait state (reason/orig_due/missed unchanged).
        let typed_before = managed.transport.terminal().test_input_typed();
        arm_flip.store(true, Ordering::Release);
        {
            let mut ws = handle
                .shared
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let w0 = handle.wake_count();
            *managed
                .question_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = QuestionState::None;
            ws.gen = ws.gen.wrapping_add(1);
            handle.shared.cv.notify_all();
            drop(ws);
            let dl = Instant::now() + Duration::from_secs(2);
            while handle.wake_count() <= w0 {
                assert!(Instant::now() < dl, "cycle 2 did not wake");
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(handle.wait_until_parked(Duration::from_secs(2)));
        let conv_calls_cycle2 = calls.load(Ordering::Acquire);
        let saves_after_cycle2 = counting_store.save_calls.load(Ordering::Acquire);
        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        let delivered = delivered_count_in_store(&file_store, &loop_id);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(conv_calls_cycle2 >= 2);
        assert_eq!(delivered, 0);
        assert_eq!(typed_after, typed_before);
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(
            saves_after_cycle2, saves_after_cycle1,
            "identical second-observe Wait must not trigger a redundant store.save()"
        );
    }

    #[test]
    fn scheduler_second_observe_identical_wait_with_dirty_sibling_stop_persists_both() {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            LoopTabPort, NewLoopSpec, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("gate-wake-dirty-sib");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::OpenHere);
        let arm_flip = Arc::new(AtomicBool::new(false));
        let arm_flip_cb = Arc::clone(&arm_flip);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let weak_state = Arc::downgrade(&state);
        let target_id = info.id;
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                if arm_flip_cb.load(Ordering::Acquire) {
                    let n = calls_cb.fetch_add(1, Ordering::AcqRel);
                    if n == 0 {
                        if let Some(st) = weak_state.upgrade() {
                            if let Some(s) = st.get_managed(target_id) {
                                *s.question_state
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner) =
                                    QuestionState::OpenHere;
                            }
                        }
                    }
                }
                Some("conv-dirty-new".to_owned())
            })),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let port = state.loop_tab_port(info.id).expect("port");
        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        // Add `old_loop` (due at 200_000) BEFORE `new_loop` (due at 120_000):
        // in cycle 1 (now=120_000) `old_loop` is not yet due and is skipped;
        // in cycle 2 (now=200_000) `old_loop` runs first and hits Stop, then
        // `new_loop` hits Allow -> second-observe identical Wait.
        let old_rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-dirty-old".to_owned(),
                    },
                    label: "dirty-old".to_owned(),
                    prompt: "stale loop".to_owned(),
                    interval_ms: 200_000,
                },
                0,
            )
            .expect("seed old loop");
        // `new_loop`: interval=120_000, due at 120_000. At now=200_000,
        // `(200_000 - 120_000)/120_000 + 1 == 1` so missed_count stays 1.
        let new_rec = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-dirty-new".to_owned(),
                    },
                    label: "dirty-new".to_owned(),
                    prompt: "hello loop".to_owned(),
                    interval_ms: 120_000,
                },
                0,
            )
            .expect("seed new loop");
        let new_id = new_rec.id;
        let old_id = old_rec.id;
        file_store
            .save(&seed.snapshot())
            .expect("persist seeded loops");

        let counting_store = Arc::new(CountingSaveStore::new(file_store.clone()));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&counting_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        // Cycle 1 at now=120_000: only `new_loop` is due -> persists initial Wait.
        run_due_cycle_and_assert_parked(&handle, &clock, 120_000);
        let saves_after_cycle1 = counting_store.save_calls.load(Ordering::Acquire);
        assert_eq!(saves_after_cycle1, 1);

        // Cycle 2 at now=200_000: `old_loop` becomes due and hits Stop, while
        // `new_loop` hits the identical Wait on second observe (missed still 1).
        let typed_before = managed.transport.terminal().test_input_typed();
        arm_flip.store(true, Ordering::Release);
        {
            let mut ws = handle
                .shared
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let w0 = handle.wake_count();
            clock.set_ms(200_000);
            *managed
                .question_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = QuestionState::None;
            ws.gen = ws.gen.wrapping_add(1);
            handle.shared.cv.notify_all();
            drop(ws);
            let dl = Instant::now() + Duration::from_secs(2);
            while handle.wake_count() <= w0 {
                assert!(Instant::now() < dl, "cycle 2 did not wake");
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(handle.wait_until_parked(Duration::from_secs(2)));
        let conv_calls_cycle2 = calls.load(Ordering::Acquire);
        let saves_after_cycle2 = counting_store.save_calls.load(Ordering::Acquire);
        let typed_after = managed.transport.terminal().test_input_typed();
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();

        let snap = file_store
            .load()
            .expect("reload dirty sibling snapshot")
            .snapshot;
        let old_final = snap
            .records
            .iter()
            .find(|r| r.id == old_id)
            .expect("old loop record");
        let new_final = snap
            .records
            .iter()
            .find(|r| r.id == new_id)
            .expect("new loop record");
        let old_stopped = old_final.paused_individual
            && old_final.waiting_reason.as_deref() == Some("分頁對話已變更")
            && old_final.attempts.len() == 1
            && old_final.attempts[0].outcome == AttemptOutcome::Stopped;
        let new_unchanged_wait = !new_final.paused_individual
            && new_final.waiting_reason.as_deref() == Some("等待你回覆問題")
            && new_final.orig_due_ms == Some(120_000)
            && new_final.missed_count == 1
            && new_final.attempts.is_empty();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(conv_calls_cycle2 >= 2);
        assert_eq!(typed_after, typed_before);
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(
            saves_after_cycle2,
            saves_after_cycle1 + 1,
            "dirty sibling Stop in same cycle must persist exactly once alongside unchanged Wait"
        );
        assert!(old_stopped, "old sibling must be persisted as Stopped");
        assert!(
            new_unchanged_wait,
            "new loop Wait metadata must remain unchanged"
        );
    }

    #[test]
    fn queued_paste_refused_when_question_becomes_open_here() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("ask-queued-paste-open");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        assert_eq!(
            state
                .loop_tab_port(info.id)
                .expect("port")
                .observe()
                .question,
            QuestionState::None
        );
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-paste-open".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-paste-open",
            "ask-paste-open",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let saw_span = Arc::new(AtomicBool::new(false));
        let saw_span_cb = Arc::clone(&saw_span);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_span_cb.store(true, Ordering::Release);
            }
            let _ = entered_tx.try_send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before = term.test_input_typed();
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("guarded paste must reach before_master_write_hook");

        // Same PID/PGID/generation, no stop: real trusted question becomes OpenHere.
        state.set_asking(vec![info.id]);
        let obs_q = port.observe().question;
        assert_eq!(obs_q, QuestionState::OpenHere);
        let _ = release_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let delivered = delivered_count_in_store(&store, &loop_id);
        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_bytes = saw_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "scheduler must return to parked state after queued paste OpenHere refusal"
        );
        assert!(saw_span.load(Ordering::Acquire));
        assert_eq!(queued_bytes, b"\x1b[200~hello loop\x1b[201~");
        assert_eq!(
            delivered, 0,
            "queued paste must not deliver after question becomes OpenHere"
        );
        assert_eq!(
            typed_after, typed_before,
            "queued guarded paste must write ZERO bytes after question becomes OpenHere"
        );
        assert_eq!(seq_after, before.report_seq);
        assert!(lock_free);
    }

    #[test]
    fn queued_paste_refused_when_last_trusted_subscriber_disconnects() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("ask-queued-paste-unver");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-paste-unver".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-paste-unver",
            "ask-paste-unver",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let saw_span = Arc::new(AtomicBool::new(false));
        let saw_span_cb = Arc::clone(&saw_span);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_span_cb.store(true, Ordering::Release);
            }
            let _ = entered_tx.try_send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before = term.test_input_typed();
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("guarded paste must reach before_master_write_hook");

        // Disconnect the last trusted window subscriber -> Unverifiable.
        state.remove_subscriber(&sub);
        assert_eq!(port.observe().question, QuestionState::Unverifiable);
        let _ = release_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let delivered = delivered_count_in_store(&store, &loop_id);
        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_bytes = saw_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "scheduler must return to parked state after queued paste Unverifiable refusal"
        );
        assert!(saw_span.load(Ordering::Acquire));
        assert_eq!(queued_bytes, b"\x1b[200~hello loop\x1b[201~");
        assert_eq!(
            delivered, 0,
            "queued paste must not deliver after question becomes Unverifiable"
        );
        assert_eq!(
            typed_after, typed_before,
            "queued guarded paste must write ZERO bytes after trusted subscriber disconnects"
        );
        assert_eq!(seq_after, before.report_seq);
        assert!(lock_free);
    }

    #[test]
    fn queued_enter_held_unknown_when_question_becomes_open_here() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("ask-queued-cr-open");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-cr-open".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-cr-open",
            "ask-cr-open",
            60_000,
        );

        let (save2_tx, save2_rx) = std::sync::mpsc::sync_channel(1);
        let (save2_rel_tx, save2_rel_rx) = std::sync::mpsc::sync_channel(1);
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            2,
            save2_tx,
            save2_rel_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        save2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause at pre-Enter save #2 after paste succeeded");

        let (cr_entered_tx, cr_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (cr_rel_tx, cr_rel_rx) = std::sync::mpsc::sync_channel(1);
        let saw_cr_span = Arc::new(AtomicBool::new(false));
        let saw_cr_span_cb = Arc::clone(&saw_cr_span);
        let saw_cr = Arc::new(Mutex::new(Vec::new()));
        let saw_cr_cb = Arc::clone(&saw_cr);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_cr_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_cr_span_cb.store(true, Ordering::Release);
            }
            let _ = cr_entered_tx.try_send(());
            let _ = cr_rel_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before_cr = term.test_input_typed();
        let _ = save2_rel_tx.try_send(());
        cr_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued CR must reach before_master_write_hook");

        state.set_asking(vec![info.id]);
        assert_eq!(port.observe().question, QuestionState::OpenHere);
        let _ = cr_rel_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_cr = saw_cr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let raw_loaded = file_store
            .load()
            .expect("reload snapshot after queued CR OpenHere");
        let raw_delivered = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let raw_has_unknown = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(raw_loaded.snapshot)
            .expect("recover snapshot after queued CR OpenHere");
        let pending_review = recovered.get(&loop_id).expect("loop").pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "scheduler must return to parked state after queued CR OpenHere refusal"
        );
        assert!(saw_cr_span.load(Ordering::Acquire));
        assert_eq!(queued_cr, b"\r");
        assert_eq!(
            typed_after, typed_before_cr,
            "queued CR must never be written to terminal after question becomes OpenHere"
        );
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(raw_delivered, 0);
        assert!(raw_has_unknown && pending_review && next_wake.is_none());
        assert!(lock_free);
    }

    #[test]
    fn queued_enter_held_unknown_when_last_trusted_subscriber_disconnects() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("ask-queued-cr-unver");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-cr-unver".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-cr-unver",
            "ask-cr-unver",
            60_000,
        );

        let (save2_tx, save2_rx) = std::sync::mpsc::sync_channel(1);
        let (save2_rel_tx, save2_rel_rx) = std::sync::mpsc::sync_channel(1);
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            2,
            save2_tx,
            save2_rel_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        save2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause at pre-Enter save #2 after paste succeeded");

        let (cr_entered_tx, cr_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (cr_rel_tx, cr_rel_rx) = std::sync::mpsc::sync_channel(1);
        let saw_cr_span = Arc::new(AtomicBool::new(false));
        let saw_cr_span_cb = Arc::clone(&saw_cr_span);
        let saw_cr = Arc::new(Mutex::new(Vec::new()));
        let saw_cr_cb = Arc::clone(&saw_cr);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_cr_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_cr_span_cb.store(true, Ordering::Release);
            }
            let _ = cr_entered_tx.try_send(());
            let _ = cr_rel_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before_cr = term.test_input_typed();
        let _ = save2_rel_tx.try_send(());
        cr_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued CR must reach before_master_write_hook");

        state.remove_subscriber(&sub);
        assert_eq!(port.observe().question, QuestionState::Unverifiable);
        let _ = cr_rel_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_cr = saw_cr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let raw_loaded = file_store
            .load()
            .expect("reload snapshot after queued CR Unverifiable");
        let raw_delivered = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let raw_has_unknown = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(raw_loaded.snapshot)
            .expect("recover snapshot after queued CR Unverifiable");
        let pending_review = recovered.get(&loop_id).expect("loop").pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "scheduler must return to parked state after queued CR Unverifiable refusal"
        );
        assert!(saw_cr_span.load(Ordering::Acquire));
        assert_eq!(queued_cr, b"\r");
        assert_eq!(
            typed_after, typed_before_cr,
            "queued CR must never be written to terminal after trusted subscriber disconnects"
        );
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(raw_delivered, 0);
        assert!(raw_has_unknown && pending_review && next_wake.is_none());
        assert!(lock_free);
    }

    #[test]
    fn queued_paste_and_enter_deliver_once_when_trusted_ask_unchanged() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("ask-queued-ctrl");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        assert_eq!(
            state
                .loop_tab_port(info.id)
                .expect("port")
                .observe()
                .question,
            QuestionState::None
        );
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-ctrl".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-ctrl",
            "ask-ctrl",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let saw_span = Arc::new(AtomicBool::new(false));
        let saw_span_cb = Arc::clone(&saw_span);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_span_cb.store(true, Ordering::Release);
            }
            let _ = entered_tx.try_send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        })));

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("guarded paste must reach before_master_write_hook");

        // Leave trusted ask unchanged (`QuestionState::None`) and release.
        let _ = release_tx.try_send(());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));
        handle.stop_and_join();

        let delivered = delivered_count_in_store(&store, &loop_id);
        let seq_after = port.observe().report_seq;
        let queued_bytes = saw_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_span.load(Ordering::Acquire));
        assert_eq!(queued_bytes, b"\x1b[200~hello loop\x1b[201~");
        assert_eq!(
            delivered, 1,
            "control with unchanged trusted ask must deliver once"
        );
        assert!(seq_after > before.report_seq);
    }

    #[test]
    fn queued_paste_stays_revoked_after_open_here_then_clear_aba() {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("ask-queued-paste-aba");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-paste-aba".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-paste-aba",
            "ask-paste-aba",
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let saw_span = Arc::new(AtomicBool::new(false));
        let saw_span_cb = Arc::clone(&saw_span);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_span_cb.store(true, Ordering::Release);
            }
            let _ = entered_tx.try_send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before = term.test_input_typed();
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("guarded paste must reach before_master_write_hook");

        // ABA: OpenHere -> clear back to None before releasing the queued paste span.
        state.set_asking(vec![info.id]);
        assert_eq!(port.observe().question, QuestionState::OpenHere);
        state.set_asking(vec![]);
        assert_eq!(port.observe().question, QuestionState::None);

        let _ = release_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let delivered = delivered_count_in_store(&store, &loop_id);
        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_bytes = saw_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "scheduler must return to parked state after paste ABA revocation"
        );
        assert!(saw_span.load(Ordering::Acquire));
        assert_eq!(queued_bytes, b"\x1b[200~hello loop\x1b[201~");
        assert_eq!(
            delivered, 0,
            "queued paste must remain revoked after OpenHere -> None ABA"
        );
        assert_eq!(
            typed_after, typed_before,
            "queued guarded paste must write ZERO bytes after OpenHere -> None ABA"
        );
        assert_eq!(seq_after, before.report_seq);
        assert!(lock_free);
    }

    #[test]
    fn queued_enter_stays_revoked_after_open_here_then_clear_aba() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("ask-queued-cr-aba");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-cr-aba".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-cr-aba",
            "ask-cr-aba",
            60_000,
        );

        let (save2_tx, save2_rx) = std::sync::mpsc::sync_channel(1);
        let (save2_rel_tx, save2_rel_rx) = std::sync::mpsc::sync_channel(1);
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            2,
            save2_tx,
            save2_rel_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        save2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause at pre-Enter save #2 after paste succeeded");

        let (cr_entered_tx, cr_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (cr_rel_tx, cr_rel_rx) = std::sync::mpsc::sync_channel(1);
        let saw_cr_span = Arc::new(AtomicBool::new(false));
        let saw_cr_span_cb = Arc::clone(&saw_cr_span);
        let saw_cr = Arc::new(Mutex::new(Vec::new()));
        let saw_cr_cb = Arc::clone(&saw_cr);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_cr_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_cr_span_cb.store(true, Ordering::Release);
            }
            let _ = cr_entered_tx.try_send(());
            let _ = cr_rel_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before_cr = term.test_input_typed();
        let _ = save2_rel_tx.try_send(());
        cr_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued CR must reach before_master_write_hook");

        // ABA: OpenHere -> clear back to None before releasing the queued CR span.
        state.set_asking(vec![info.id]);
        assert_eq!(port.observe().question, QuestionState::OpenHere);
        state.set_asking(vec![]);
        assert_eq!(port.observe().question, QuestionState::None);

        let _ = cr_rel_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_cr = saw_cr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let raw_loaded = file_store
            .load()
            .expect("reload snapshot after queued CR ABA");
        let raw_delivered = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let raw_has_unknown = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(raw_loaded.snapshot)
            .expect("recover snapshot after queued CR ABA");
        let pending_review = recovered.get(&loop_id).expect("loop").pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "scheduler must return to parked state after CR ABA revocation"
        );
        assert!(saw_cr_span.load(Ordering::Acquire));
        assert_eq!(queued_cr, b"\r");
        assert_eq!(
            typed_after, typed_before_cr,
            "queued CR must remain revoked and write ZERO bytes after OpenHere -> None ABA"
        );
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(raw_delivered, 0);
        assert!(raw_has_unknown && pending_review && next_wake.is_none());
        assert!(lock_free);
    }

    #[test]
    fn ordinary_human_keys_replay_once_in_order_while_question_open_here() {
        use crate::loops::{LoopTabPort, QuestionState};

        let (state, info, capture) = spawn_capture_cat_in_daemon("human-ask-open");
        let sub = state.register_subscriber();
        state.set_asking(vec![info.id]);
        assert_eq!(
            state
                .loop_tab_port(info.id)
                .expect("port")
                .observe()
                .question,
            QuestionState::OpenHere
        );

        {
            let _guard = state
                .try_acquire_loop_delivery_lock(info.id)
                .expect("acquire direct guard");
            let r1 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"xy"),
                },
            );
            let r2 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"z"),
                },
            );
            assert!(matches!(r1, DaemonResponse::Ok));
            assert!(matches!(r2, DaemonResponse::Ok));
        }

        let r3 = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"w"),
            },
        );
        assert!(matches!(r3, DaemonResponse::Ok));

        let received = capture.wait_for_len(4, Duration::from_secs(2));
        // Send a trailing sentinel byte to deterministically confirm no extra
        // late replay, paste, or Enter appeared after `xyzw`.
        let r4 = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"!"),
            },
        );
        assert!(matches!(r4, DaemonResponse::Ok));
        let with_sentinel = capture.wait_for_len(5, Duration::from_secs(2));

        state.remove_subscriber(&sub);
        state.shutdown();

        assert_eq!(
            received, b"xyzw",
            "ordinary human keys must replay exact `xyzw` once while QuestionState::OpenHere"
        );
        assert_eq!(
            with_sentinel, b"xyzw!",
            "no late duplicate, loop paste, or Enter may follow `xyzw`"
        );
    }

    #[test]
    fn ordinary_human_keys_replay_once_in_order_while_question_unverifiable() {
        use crate::loops::{LoopTabPort, QuestionState};

        let (state, info, capture) = spawn_capture_cat_in_daemon("human-ask-unver");
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.remove_subscriber(&sub);
        assert_eq!(
            state
                .loop_tab_port(info.id)
                .expect("port")
                .observe()
                .question,
            QuestionState::Unverifiable
        );

        {
            let _guard = state
                .try_acquire_loop_delivery_lock(info.id)
                .expect("acquire direct guard");
            let r1 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"xy"),
                },
            );
            let r2 = dispatch_request(
                &state,
                DaemonRequest::WriteUser {
                    id: info.id,
                    bytes_b64: BASE64.encode(b"z"),
                },
            );
            assert!(matches!(r1, DaemonResponse::Ok));
            assert!(matches!(r2, DaemonResponse::Ok));
        }

        let r3 = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"w"),
            },
        );
        assert!(matches!(r3, DaemonResponse::Ok));

        let received = capture.wait_for_len(4, Duration::from_secs(2));
        let r4 = dispatch_request(
            &state,
            DaemonRequest::WriteUser {
                id: info.id,
                bytes_b64: BASE64.encode(b"!"),
            },
        );
        assert!(matches!(r4, DaemonResponse::Ok));
        let with_sentinel = capture.wait_for_len(5, Duration::from_secs(2));

        state.shutdown();

        assert_eq!(
            received, b"xyzw",
            "ordinary human keys must replay exact `xyzw` once while QuestionState::Unverifiable"
        );
        assert_eq!(
            with_sentinel, b"xyzw!",
            "no late duplicate, loop paste, or Enter may follow `xyzw`"
        );
    }

    #[test]
    fn confirm_timeout_unknown_preserves_latest_same_job_working_seq() {
        use crate::loops::{
            AgentStatus, AttemptOutcome, AttemptSource, CallerContext, DaemonLoopDriver,
            FileLoopStore, GateDecision, LoopBinding, LoopEngine, LoopStore, LoopTabPort,
            NewLoopSpec, QuestionState, UnknownResolution,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("ask-seq-timeout");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info) = spawn_responder_claude_box_in_daemon("''");
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-seq-to".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        let before_job = before.live_job.expect("live_job");
        let pgid = before_job.job_id as i32;
        assert_eq!(before.question, QuestionState::None);

        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut engine = LoopEngine::new();
        let a = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-ask-seq-to".into(),
                    },
                    label: "a".into(),
                    prompt: "hello loop".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add a");
        let b = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-ask-seq-to".into(),
                    },
                    label: "b".into(),
                    prompt: "second loop".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add b");

        let session = state.get_managed(info.id).expect("session");
        let sess_enter = Arc::clone(&session);
        *session
            .after_enter_submit_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            let term = sess_enter.transport.terminal();
            term.test_apply_osc_status_without_jobs("state=working:app=claude-code", Some(pgid));
            term.test_refresh_jobs();
        }));

        let seen_seq = Arc::new(AtomicU64::new(0));
        let seen_seq_cb = Arc::clone(&seen_seq);
        let before_seq = before.report_seq;
        *session
            .on_confirm_poll_snapshot_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move |snap| {
            assert_eq!(snap.job_id, Some(before_job.job_id));
            assert_eq!(snap.job_generation, Some(before_job.generation));
            assert_eq!(snap.state, Some(crate::terminal::State::Working));
            assert!(snap.report_seq > before_seq);
            seen_seq_cb.store(snap.report_seq, Ordering::Release);
        }));

        let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
        let res = driver
            .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
            .expect("deliver times out as UnknownAfterCrash");
        let working_seq = seen_seq.load(Ordering::Acquire);

        let on_disk = store.load().expect("reload after timeout unknown");
        let disk_att_seq = on_disk
            .snapshot
            .records
            .iter()
            .find(|r| r.id == a.id)
            .and_then(|r| r.attempts.last())
            .and_then(|att| att.report_seq);
        let disk_hold_seq = on_disk
            .snapshot
            .tab_holds
            .iter()
            .find(|h| h.loop_id == a.id)
            .and_then(|h| h.report_seq);

        driver
            .resolve_unknown_and_save(&a.id, UnknownResolution::MarkSent, 61_000)
            .expect("resolve MarkSent");
        let reloaded = store.load().expect("reload after MarkSent");
        let mut eng2 = LoopEngine::new();
        eng2.recover_after_restart(reloaded.snapshot)
            .expect("recover after MarkSent");

        let mut replay_w = before.clone();
        replay_w.status = Some(AgentStatus::Working);
        replay_w.report_seq = working_seq;
        let mut replay_d = before.clone();
        replay_d.status = Some(AgentStatus::Done);
        replay_d.report_seq = working_seq.saturating_add(1);
        let replay_w_dec = eng2.evaluate_gate(&b.id, &replay_w);
        let replay_d_dec = eng2.evaluate_gate(&b.id, &replay_d);

        let mut fresh_w = before.clone();
        fresh_w.status = Some(AgentStatus::Working);
        fresh_w.report_seq = working_seq.saturating_add(1);
        let mut fresh_d = before;
        fresh_d.status = Some(AgentStatus::Done);
        fresh_d.report_seq = working_seq.saturating_add(2);
        let fresh_w_dec = eng2.evaluate_gate(&b.id, &fresh_w);
        let fresh_d_dec = eng2.evaluate_gate(&b.id, &fresh_d);

        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            res.outcome.attempt.outcome,
            AttemptOutcome::UnknownAfterCrash
        );
        assert!(working_seq > before_seq);
        assert_eq!(
            disk_att_seq,
            Some(working_seq),
            "persisted unknown attempt must retain latest same-job Working seq"
        );
        assert_eq!(
            disk_hold_seq,
            Some(working_seq),
            "persisted TabHold must retain latest same-job Working seq"
        );
        assert!(matches!(replay_w_dec, Ok(GateDecision::Wait { .. })));
        assert!(
            matches!(replay_d_dec, Ok(GateDecision::Wait { .. })),
            "replayed same-job W(working_seq)->D(working_seq+1) must stay Wait after MarkSent"
        );
        assert!(matches!(fresh_w_dec, Ok(GateDecision::Wait { .. })));
        assert_eq!(
            fresh_d_dec,
            Ok(GateDecision::Allow {
                live_job: before_job
            })
        );
    }

    #[test]
    fn pre_enter_question_refusal_preserves_latest_same_job_working_seq() {
        use crate::loops::{
            AgentStatus, AttemptOutcome, AttemptSource, CallerContext, DaemonLoopDriver,
            FileLoopStore, GateDecision, LoopBinding, LoopEngine, LoopStore, LoopTabPort,
            NewLoopSpec, QuestionState, UnknownResolution,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("ask-seq-pre-enter");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info) = spawn_responder_claude_box_in_daemon("''");
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-seq-pre".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let before = port.observe();
        let before_job = before.live_job.expect("live_job");
        let pgid = before_job.job_id as i32;
        assert_eq!(before.question, QuestionState::None);

        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut engine = LoopEngine::new();
        let a = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-ask-seq-pre".into(),
                    },
                    label: "a".into(),
                    prompt: "hello loop".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add a");
        let b = engine
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-ask-seq-pre".into(),
                    },
                    label: "b".into(),
                    prompt: "second loop".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add b");

        let seen_seq = Arc::new(AtomicU64::new(0));
        let seen_seq_cb = Arc::clone(&seen_seq);
        let saw_verbatim = Arc::new(AtomicBool::new(false));
        let saw_verbatim_cb = Arc::clone(&saw_verbatim);
        let state_cb = Arc::clone(&state);
        let term_cb = Arc::clone(
            state
                .get_managed(info.id)
                .expect("session")
                .transport
                .terminal(),
        );
        let before_seq = before.report_seq;
        let id = info.id;

        let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
        let res = driver
            .deliver_due_once_with_hook(
                &a.id,
                AttemptSource::Scheduled,
                60_000,
                &port,
                move |_eng, p| {
                    let verbatim = p
                        .pre_enter_observe("hello loop")
                        .pasted_text_matches_verbatim;
                    saw_verbatim_cb.store(verbatim, Ordering::Release);
                    term_cb.test_apply_osc_status_without_jobs(
                        "state=working:app=claude-code",
                        Some(pgid),
                    );
                    term_cb.test_refresh_jobs();
                    state_cb.set_asking(vec![id]);
                    let obs_after = p.observe();
                    assert_eq!(obs_after.live_job, Some(before_job));
                    assert!(obs_after.report_seq > before_seq);
                    assert_eq!(obs_after.question, QuestionState::OpenHere);
                    seen_seq_cb.store(obs_after.report_seq, Ordering::Release);
                },
            )
            .expect("deliver pre-Enter question refusal returns UnknownAfterCrash");
        let working_seq = seen_seq.load(Ordering::Acquire);

        let on_disk = store.load().expect("reload after pre-Enter unknown");
        let disk_att_seq = on_disk
            .snapshot
            .records
            .iter()
            .find(|r| r.id == a.id)
            .and_then(|r| r.attempts.last())
            .and_then(|att| att.report_seq);
        let disk_hold_seq = on_disk
            .snapshot
            .tab_holds
            .iter()
            .find(|h| h.loop_id == a.id)
            .and_then(|h| h.report_seq);

        driver
            .resolve_unknown_and_save(&a.id, UnknownResolution::MarkSent, 61_000)
            .expect("resolve MarkSent");
        let reloaded = store.load().expect("reload after MarkSent");
        let mut eng2 = LoopEngine::new();
        eng2.recover_after_restart(reloaded.snapshot)
            .expect("recover after MarkSent");

        let mut replay_w = before.clone();
        replay_w.status = Some(AgentStatus::Working);
        replay_w.report_seq = working_seq;
        let mut replay_d = before.clone();
        replay_d.status = Some(AgentStatus::Done);
        replay_d.report_seq = working_seq.saturating_add(1);
        let replay_w_dec = eng2.evaluate_gate(&b.id, &replay_w);
        let replay_d_dec = eng2.evaluate_gate(&b.id, &replay_d);

        let mut fresh_w = before.clone();
        fresh_w.status = Some(AgentStatus::Working);
        fresh_w.report_seq = working_seq.saturating_add(1);
        let mut fresh_d = before;
        fresh_d.status = Some(AgentStatus::Done);
        fresh_d.report_seq = working_seq.saturating_add(2);
        let fresh_w_dec = eng2.evaluate_gate(&b.id, &fresh_w);
        let fresh_d_dec = eng2.evaluate_gate(&b.id, &fresh_d);

        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_verbatim.load(Ordering::Acquire));
        assert_eq!(
            res.outcome.attempt.outcome,
            AttemptOutcome::UnknownAfterCrash
        );
        assert_eq!(
            res.enter_report_seq, None,
            "pre-Enter question refusal must submit ZERO Enter/CR"
        );
        assert!(working_seq > before_seq);
        assert_eq!(
            disk_att_seq,
            Some(working_seq),
            "persisted unknown attempt must retain latest same-job Working seq"
        );
        assert_eq!(
            disk_hold_seq,
            Some(working_seq),
            "persisted TabHold must retain latest same-job Working seq"
        );
        assert!(matches!(replay_w_dec, Ok(GateDecision::Wait { .. })));
        assert!(
            matches!(replay_d_dec, Ok(GateDecision::Wait { .. })),
            "replayed same-job W(working_seq)->D(working_seq+1) must stay Wait after MarkSent"
        );
        assert!(matches!(fresh_w_dec, Ok(GateDecision::Wait { .. })));
        assert_eq!(
            fresh_d_dec,
            Ok(GateDecision::Allow {
                live_job: before_job
            })
        );
    }

    #[test]
    fn confirm_must_not_mint_new_auth_after_pre_enter_open_here_then_clear_aba() {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("ask-pre-enter-aba");
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-ask-pre-aba".to_owned()))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-ask-pre-aba",
            "ask-pre-aba",
            60_000,
        );

        let (save2_tx, save2_rx) = std::sync::mpsc::sync_channel(1);
        let (save2_rel_tx, save2_rel_rx) = std::sync::mpsc::sync_channel(1);
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            2,
            save2_tx,
            save2_rel_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        // Phase 1 paste has succeeded; worker is paused at pre-Enter intent save #2
        // BEFORE entering confirm (not inside queued CR hook).
        save2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause at pre-Enter save #2 after paste succeeded");

        let typed_at_save2 = term.test_input_typed();
        state.set_asking(vec![info.id]);
        assert_eq!(port.observe().question, QuestionState::OpenHere);
        state.set_asking(vec![]);
        assert_eq!(port.observe().question, QuestionState::None);

        let _ = save2_rel_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let raw_loaded = file_store
            .load()
            .expect("reload snapshot after pre-Enter ABA");
        let raw_delivered = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let raw_has_unknown = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(raw_loaded.snapshot)
            .expect("recover snapshot after pre-Enter ABA");
        let pending_review = recovered.get(&loop_id).expect("loop").pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "scheduler must return to parked state after pre-Enter ABA refusal"
        );
        assert_eq!(
            typed_after, typed_at_save2,
            "confirm must NOT mint a fresh AuthEpochGuard and send CR after pre-Enter OpenHere -> None ABA"
        );
        assert_eq!(seq_after, before.report_seq);
        assert_eq!(raw_delivered, 0);
        assert!(raw_has_unknown && pending_review && next_wake.is_none());
        assert!(lock_free);
    }

    fn spawn_human_turn_responder_in_daemon(
        state: &Arc<DaemonState>,
        human_received: &Path,
        loop_paste_seen: &Path,
        allow_working: &Path,
        allow_done: &Path,
        rx_log: &Path,
        conv_id: &'static str,
    ) -> (SessionInfo, crate::loops::TabObservation) {
        spawn_human_turn_responder_with_echo_gate(
            state,
            human_received,
            loop_paste_seen,
            allow_working,
            allow_done,
            rx_log,
            None,
            conv_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_human_turn_responder_with_echo_gate(
        state: &Arc<DaemonState>,
        human_received: &Path,
        loop_paste_seen: &Path,
        allow_working: &Path,
        allow_done: &Path,
        rx_log: &Path,
        allow_echo: Option<&Path>,
        conv_id: &'static str,
    ) -> (SessionInfo, crate::loops::TabObservation) {
        use crate::loops::QuestionState;

        let py = r#"
import os, select, sys, termios, time
human_p, paste_p, work_p, done_p, rx_p, echo_p = sys.argv[1:7]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
edge = "─" * 80
def emit(s):
    os.write(1, s.encode("utf-8"))
emit(f"\x1b[?2004h\x1b]7501;state=done:app=claude-code\x07\x1b[2J\x1b[H{edge}\r\n❯ \r\n{edge}\r\nready\x1b[2;3H")
paste_seq = b"\x1b[200~hello loop\x1b[201~"
buf = bytearray()
human_done = False
paste_done = False
echo_done = False
enter_done = False
work_sent = False
done_sent = False
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    if not work_sent and os.path.exists(work_p):
        work_sent = True
        emit("\x1b]7501;state=working:app=claude-code\x07")
    if not done_sent and os.path.exists(done_p):
        done_sent = True
        emit("\x1b]7501;state=done:app=claude-code\x07")
    if paste_done and not echo_done and (not echo_p or os.path.exists(echo_p)):
        echo_done = True
        emit("\x1b[2;1H\x1b[K❯ hello loop\x1b[2;13H")
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        buf.extend(chunk)
        with open(rx_p, "ab") as f:
            f.write(chunk)
        if not human_done and bytes(buf).startswith(b"x\r"):
            human_done = True
            with open(human_p, "wb") as f:
                f.write(b"1")
        if not paste_done and paste_seq in buf:
            paste_done = True
            with open(paste_p, "wb") as f:
                f.write(b"1")
            if not echo_p or os.path.exists(echo_p):
                echo_done = True
                emit("\x1b[2;1H\x1b[K❯ hello loop\x1b[2;13H")
        if paste_done and not enter_done:
            idx = bytes(buf).find(paste_seq)
            if idx >= 0 and b"\r" in bytes(buf)[idx + len(paste_seq):]:
                enter_done = True
                emit("\x1b]7501;state=working:app=claude-code\x07\x1b[2;1H\x1b[K❯ \x1b[2;3H")
"#;
        let echo_arg = allow_echo
            .map(|p| p.as_os_str().to_owned())
            .unwrap_or_default();
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            OsString::from("-c"),
            OsString::from(
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$6\" \"$7\"; rc=$?; exit $rc",
            ),
            OsString::from("rusterm-shell"),
            OsString::from(py),
            human_received.as_os_str().to_owned(),
            loop_paste_seen.as_os_str().to_owned(),
            allow_working.as_os_str().to_owned(),
            allow_done.as_os_str().to_owned(),
            rx_log.as_os_str().to_owned(),
            echo_arg,
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn human-turn python responder");
        let before = wait_for_responder_ready(state, &info, true);
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| Some(conv_id.to_owned()))),
        );
        let _ = state.loop_tab_port(info.id).expect("port");
        (info, before)
    }

    #[test]
    fn human_enter_queued_in_hook_blocks_loop_paste_ahead() {
        use crate::loops::{FileLoopStore, LoopStore};

        let (dir, store_path) = alloc_private_loop_store_dir("human-turn-queued");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) = spawn_human_turn_responder_in_daemon(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            "conv-human-turn-queued",
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-human-turn-queued",
            "human-turn-queued",
            60_000,
        );

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x"),
            DaemonResponse::Ok
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        assert_parked_wait_snapshot(&store, &loop_id);

        // Hold human `\r` inside `before_master_write_hook`.
        let (cr_entered_tx, cr_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (cr_rel_tx, cr_rel_rx) = std::sync::mpsc::sync_channel(1);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            if queued == b"\r" {
                let _ = cr_entered_tx.try_send(());
                let _ = cr_rel_rx.recv_timeout(Duration::from_secs(3));
            }
        })));
        let w0 = handle.wake_count();
        let typed_before_cr = term.test_input_typed();
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        cr_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued human CR must reach before_master_write_hook");

        // Wait for scheduler to react (`wake_count > w0`), then wait boundedly
        // until it either queues a guarded loop paste OR parks again.
        let wake_dl = Instant::now() + Duration::from_secs(2);
        while handle.wake_count() == w0 && Instant::now() < wake_dl {
            thread::sleep(Duration::from_millis(5));
        }
        let woke = handle.wake_count() > w0;
        let check_dl = Instant::now() + Duration::from_millis(500);
        let mut saw_guarded_paste = false;
        let mut parked_after_wake = false;
        while Instant::now() < check_dl {
            if term.test_guard_span_count() > 0 || loop_paste_seen.exists() {
                saw_guarded_paste = true;
                break;
            }
            if handle.wait_until_parked(Duration::from_millis(10)) {
                parked_after_wake = true;
                break;
            }
        }
        let typed_while_held = term.test_input_typed();
        let rx_while_held = fs::read(&rx_log).unwrap_or_default();
        let human_seen_while_held = human_received.exists();
        let delivered_while_queued = delivered_count_in_store(&store, &loop_id);
        let paste_while_queued = loop_paste_seen.exists();
        let _ = cr_rel_tx.try_send(());
        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(woke, "human CR enqueue must wake scheduler (w0={w0})");
        assert!(
            saw_guarded_paste || parked_after_wake,
            "must observe either a queued guarded paste or scheduler re-parked after wake"
        );
        assert_eq!(
            typed_while_held,
            (typed_before_cr.0 + 1, true),
            "ordinary Input::take records queued CR as seq+1/ends_line=true at enqueue time"
        );
        assert!(
            !human_seen_while_held && !rx_while_held.contains(&b'\r'),
            "human CR must still be held before master.write (rx={rx_while_held:?})"
        );
        assert!(
            !saw_guarded_paste,
            "loop must NOT enqueue guarded paste while human CR is still queued"
        );
        assert!(
            !paste_while_queued,
            "loop paste must NOT reach PTY while human CR is held"
        );
        assert_eq!(delivered_while_queued, 0);
    }

    #[test]
    fn human_enter_written_under_stale_done_waits_for_same_job_working_then_done() {
        use crate::loops::{AgentStatus, FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("human-turn-stale");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) = spawn_human_turn_responder_in_daemon(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            "conv-human-turn-stale",
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-human-turn-stale",
            "human-turn-stale",
            60_000,
        );

        let typed_init = term.test_input_typed();
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        // Keep fake clock at 0 until human `x\r` is actually read by the child
        // and stale Done / unchanged report_seq are verified.
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x"),
            DaemonResponse::Ok
        ));
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        let hr_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() && Instant::now() < hr_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let saw_human = human_received.exists();
        let obs_stale = port.observe();
        let typed_after_human = term.test_input_typed();

        // Now advance due time under stale Done: any early guarded paste is caught.
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let early_paste = loop_paste_seen.exists() || term.test_guard_span_count() > 0;
        let delivered_on_stale = delivered_count_in_store(&store, &loop_id);
        let typed_on_stale = term.test_input_typed();
        let rx_on_stale = fs::read(&rx_log).unwrap_or_default();

        // Emit same-job Working -> Done; only then may loop deliver once.
        fs::write(&allow_working, b"1").expect("allow working");
        let work_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().status != Some(AgentStatus::Working) && Instant::now() < work_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let working_obs = port.observe();
        let delivered_during_work = delivered_count_in_store(&store, &loop_id);

        fs::write(&allow_done, b"1").expect("allow done");
        let done_dl = Instant::now() + Duration::from_secs(3);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < done_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let delivered_after_done = delivered_count_in_store(&store, &loop_id);
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_human, "python responder must have received exact x\\r");
        assert_eq!(obs_stale.live_job, before.live_job);
        assert_eq!(obs_stale.status, Some(AgentStatus::Done));
        assert_eq!(obs_stale.report_seq, before.report_seq);
        assert_eq!(
            typed_after_human.0,
            typed_init.0 + 2,
            "only the two human writes (`x` and `\\r`) may be recorded"
        );
        assert!(
            !early_paste
                && !rx_on_stale
                    .windows(22)
                    .any(|w| w == b"\x1b[200~hello loop\x1b[201~"),
            "loop must NOT paste early under stale Done after human x\\r (rx={rx_on_stale:?})"
        );
        assert_eq!(
            typed_on_stale, typed_after_human,
            "no loop paste or Enter bytes may be typed under stale Done"
        );
        assert_eq!(delivered_on_stale, 0);
        assert_eq!(working_obs.status, Some(AgentStatus::Working));
        assert!(working_obs.report_seq > before.report_seq);
        assert_eq!(delivered_during_work, 0);
        assert_eq!(
            delivered_after_done, 1,
            "loop must deliver once after same-job Working -> Done"
        );
        assert!(seq_after > working_obs.report_seq);
    }

    #[test]
    fn human_enter_ack_idle_does_not_unlock_loop_and_same_job_completion_delivers_once() {
        use crate::loops::{AgentStatus, FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("human-turn-ack");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) = spawn_human_turn_responder_in_daemon(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            "conv-human-turn-ack",
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-human-turn-ack",
            "human-turn-ack",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        // Keep clock at 0 until human `x\r` is actually received by the child.
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x"),
            DaemonResponse::Ok
        ));
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        let hr_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() && Instant::now() < hr_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let saw_human = human_received.exists();

        // Acknowledge status and explicitly verify Idle + status_from_ack + unchanged seq.
        let ack_resp = dispatch_request(&state, DaemonRequest::AcknowledgeStatus { id: info.id });
        let obs_ack = port.observe();

        // Now advance due time: ack-synthesized Idle must NOT unlock loop.
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let paste_after_ack = loop_paste_seen.exists();
        let delivered_after_ack = delivered_count_in_store(&store, &loop_id);

        // Positive control: observe same-job fresh Working (and let scheduler observe it),
        // then emit fresh Done and expect exactly one delivery.
        fs::write(&allow_working, b"1").expect("allow working");
        let work_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().status != Some(AgentStatus::Working) && Instant::now() < work_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_work = port.observe();
        handle.wake();
        let parked_during_work = handle.wait_until_parked(Duration::from_secs(2));
        let delivered_during_work = delivered_count_in_store(&store, &loop_id);

        fs::write(&allow_done, b"1").expect("allow done");
        let done_dl = Instant::now() + Duration::from_secs(3);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < done_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let delivered_final = delivered_count_in_store(&store, &loop_id);
        let parked_final = handle.wait_until_parked(Duration::from_secs(2));

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_human, "child must have received exact x\\r");
        assert!(matches!(ack_resp, DaemonResponse::Ok));
        assert_eq!(obs_ack.status, Some(AgentStatus::Idle));
        assert!(obs_ack.status_from_ack);
        assert_eq!(obs_ack.report_seq, before.report_seq);
        assert!(
            !paste_after_ack && delivered_after_ack == 0,
            "ack-synthesized Idle must not unlock loop after human submission"
        );
        assert_eq!(obs_work.status, Some(AgentStatus::Working));
        assert!(obs_work.report_seq > before.report_seq);
        assert!(parked_during_work);
        assert_eq!(delivered_during_work, 0);
        assert_eq!(delivered_final, 1);
        assert!(parked_final);
    }

    #[test]
    fn human_enter_other_tab_working_done_does_not_unlock_loop_and_same_job_completion_delivers_once(
    ) {
        use crate::loops::{AgentStatus, FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("human-turn-other-tab");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, other_info, other_before) = spawn_empty_claude_tui_in_daemon();
        let other_pgid = other_before.live_job.expect("other live_job").job_id as i32;
        let other_port = state.loop_tab_port(other_info.id).expect("other port");
        let (info, before) = spawn_human_turn_responder_in_daemon(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            "conv-human-turn-other-tab",
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-human-turn-other-tab",
            "human-turn-other-tab",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        // Keep clock at 0 until human `x\r` is actually received by the child.
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x"),
            DaemonResponse::Ok
        ));
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        let hr_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() && Instant::now() < hr_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let saw_human = human_received.exists();

        // Trigger Working -> Done strictly on our own separate synthetic tab.
        state.test_apply_osc_status(
            other_info.id,
            "state=working:app=claude-code",
            Some(other_pgid),
        );
        let other_work = other_port.observe();
        state.test_apply_osc_status(
            other_info.id,
            "state=done:app=claude-code",
            Some(other_pgid),
        );
        let other_done = other_port.observe();
        let obs_orig_stale = port.observe();

        // Now advance due time: other tab's Working -> Done must NOT unlock original tab.
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let paste_after_other_tab = loop_paste_seen.exists();
        let delivered_after_other_tab = delivered_count_in_store(&store, &loop_id);

        // Positive control: same-job Working -> Done unlocks exactly once.
        fs::write(&allow_working, b"1").expect("allow working");
        let work_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().status != Some(AgentStatus::Working) && Instant::now() < work_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_work = port.observe();
        handle.wake();
        let parked_during_work = handle.wait_until_parked(Duration::from_secs(2));
        let delivered_during_work = delivered_count_in_store(&store, &loop_id);

        fs::write(&allow_done, b"1").expect("allow done");
        let done_dl = Instant::now() + Duration::from_secs(3);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < done_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let delivered_final = delivered_count_in_store(&store, &loop_id);
        let parked_final = handle.wait_until_parked(Duration::from_secs(2));

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_human, "child must have received exact x\\r");
        assert_eq!(other_work.status, Some(AgentStatus::Working));
        assert_eq!(other_done.status, Some(AgentStatus::Done));
        assert!(other_done.report_seq > other_before.report_seq);
        assert_eq!(obs_orig_stale.status, Some(AgentStatus::Done));
        assert_eq!(obs_orig_stale.report_seq, before.report_seq);
        assert!(
            !paste_after_other_tab && delivered_after_other_tab == 0,
            "other owned tab Working->Done must not unlock loop after human submission"
        );
        assert_eq!(obs_work.status, Some(AgentStatus::Working));
        assert!(obs_work.report_seq > before.report_seq);
        assert!(parked_during_work);
        assert_eq!(delivered_during_work, 0);
        assert_eq!(delivered_final, 1);
        assert!(parked_final);
    }

    #[test]
    fn human_held_keys_replay_with_cr_keeps_loop_waiting_for_completion() {
        use crate::loops::{AgentStatus, FileLoopStore, LoopStore, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("human-turn-held");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());
        let (info, before) = spawn_human_turn_responder_in_daemon(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            "conv-human-turn-held",
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-human-turn-held",
            "human-turn-held",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        let guard = state
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire delivery lock");
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x"),
            DaemonResponse::Ok
        ));
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        assert!(!human_received.exists());
        drop(guard);

        let hr_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() && Instant::now() < hr_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let saw_human = human_received.exists();

        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let paste_on_stale = loop_paste_seen.exists();
        let delivered_on_stale = delivered_count_in_store(&store, &loop_id);

        fs::write(&allow_working, b"1").expect("allow working");
        let work_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().status != Some(AgentStatus::Working) && Instant::now() < work_dl {
            thread::sleep(Duration::from_millis(10));
        }
        fs::write(&allow_done, b"1").expect("allow done");
        let done_dl = Instant::now() + Duration::from_secs(3);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < done_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let delivered_final = delivered_count_in_store(&store, &loop_id);

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_human);
        assert!(
            !paste_on_stale && delivered_on_stale == 0,
            "replayed human x\\r under stale Done must keep loop waiting for new completion"
        );
        assert_eq!(delivered_final, 1);
    }

    #[test]
    fn draft_clear_without_human_submit_still_wakes_without_osc_control() {
        run_draft_clear_case("human-turn-draft-ctrl", false);
    }

    fn spawn_raw_capture_cat_in_daemon(tag: &str) -> (Arc<DaemonState>, SessionInfo, CaptureFile) {
        let capture = CaptureFile::new(tag);
        let ready = capture.path.with_extension("ready");
        let _ = fs::remove_file(&ready);
        let state = Arc::new(DaemonState::new());
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            OsString::from("-c"),
            OsString::from(
                "stty -echo -icanon -isig -icrnl min 0 time 20 && printf '1' > \"$2\" && exec /bin/cat > \"$1\"",
            ),
            OsString::from("rusterm-raw-cat"),
            capture.path.as_os_str().to_owned(),
            ready.as_os_str().to_owned(),
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn raw capture cat");
        let ready_dl = Instant::now() + Duration::from_secs(2);
        while !ready.exists() {
            assert!(
                Instant::now() < ready_dl,
                "timed out waiting for raw stty ready marker ({tag})"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::remove_file(&ready);
        (state, info, capture)
    }

    #[test]
    fn human_submit_split_paste_open_delimiter_ignores_inner_cr() {
        let (state, info, capture) = spawn_raw_capture_cat_in_daemon("split-paste-open");
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );

        for chunk in [b"\x1b[20".as_slice(), b"0~".as_slice(), b"a\r".as_slice()] {
            assert!(matches!(
                state.test_dispatch_write_user(info.id, chunk),
                DaemonResponse::Ok
            ));
        }
        let received_open = capture.wait_for_len(8, Duration::from_secs(2));
        let blocking_during_open = term.is_human_turn_blocking();

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\x1b[201~hi\r"),
            DaemonResponse::Ok
        ));
        let received_all = capture.wait_for_len(17, Duration::from_secs(2));
        let blocking_after_enter = term.is_human_turn_blocking();
        state.shutdown();

        assert_eq!(received_open, b"\x1b[200~a\r");
        assert!(
            !blocking_during_open,
            "trailing `a\\r` inside split paste-open delimiter (`ESC[20` + `0~`) must NOT arm human turn"
        );
        assert_eq!(received_all, b"\x1b[200~a\r\x1b[201~hi\r");
        assert!(
            blocking_after_enter,
            "human Enter after paste-close MUST arm human turn blocking"
        );
    }

    #[test]
    fn human_submit_split_paste_close_delimiter_ignores_paste_then_arms_on_enter() {
        let (state, info, capture) = spawn_raw_capture_cat_in_daemon("split-paste-close");
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );

        for chunk in [
            b"\x1b[200~abc".as_slice(),
            b"\x1b[20".as_slice(),
            b"1~".as_slice(),
        ] {
            assert!(matches!(
                state.test_dispatch_write_user(info.id, chunk),
                DaemonResponse::Ok
            ));
        }
        let received_paste = capture.wait_for_len(15, Duration::from_secs(2));
        let blocking_during_paste = term.is_human_turn_blocking();

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"hi\r"),
            DaemonResponse::Ok
        ));
        let received_all = capture.wait_for_len(18, Duration::from_secs(2));
        let blocking_after_enter = term.is_human_turn_blocking();
        state.shutdown();

        assert_eq!(received_paste, b"\x1b[200~abc\x1b[201~");
        assert!(
            !blocking_during_paste,
            "split paste-close delimiter (`ESC[20` + `1~`) without Enter must NOT arm human turn"
        );
        assert_eq!(received_all, b"\x1b[200~abc\x1b[201~hi\r");
        assert!(
            blocking_after_enter,
            "human Enter after split paste-close delimiter MUST arm human turn blocking"
        );
    }

    #[test]
    fn human_submit_same_batch_enter_with_trailing_keys_arms_blocking() {
        let (state, info, capture) = spawn_raw_capture_cat_in_daemon("batch-trailing-keys");
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x\ry"),
            DaemonResponse::Ok
        ));
        let received = capture.wait_for_len(3, Duration::from_secs(2));
        let blocking = term.is_human_turn_blocking();
        state.shutdown();

        assert_eq!(received, b"x\ry");
        assert!(
            blocking,
            "non-tail human Enter followed by trailing keys in the same batch MUST arm blocking"
        );
    }

    #[test]
    fn human_submit_exclusions_ctrl_c_alt_enter_and_kitty_ctrl_c_do_not_arm() {
        for (tag, bytes) in [
            ("excl-ctrl-c", b"\x03".as_slice()),
            ("excl-alt-enter", b"\x1b\r".as_slice()),
            ("excl-kitty-ctrl-c", b"\x1b[99;5u".as_slice()),
        ] {
            let (state, info, capture) = spawn_raw_capture_cat_in_daemon(tag);
            let term = Arc::clone(
                state
                    .get_managed(info.id)
                    .expect("managed")
                    .transport
                    .terminal(),
            );
            assert!(matches!(
                state.test_dispatch_write_user(info.id, bytes),
                DaemonResponse::Ok
            ));
            let received = capture.wait_for_len(bytes.len(), Duration::from_secs(2));
            let blocking = term.is_human_turn_blocking();
            state.shutdown();

            assert_eq!(received, bytes, "{tag}: exact bytes must reach PTY");
            assert!(
                !blocking,
                "{tag}: excluded key sequence must NOT arm human turn blocking"
            );
        }
    }

    #[test]
    fn human_submit_kitty_enter_13u_arms_blocking() {
        let (state, info, capture) = spawn_raw_capture_cat_in_daemon("kitty-enter-13u");
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\x1b[13u"),
            DaemonResponse::Ok
        ));
        let received = capture.wait_for_len(5, Duration::from_secs(2));
        let blocking = term.is_human_turn_blocking();
        state.shutdown();

        assert_eq!(received, b"\x1b[13u");
        assert!(
            blocking,
            "Kitty Enter (`ESC[13u`) MUST arm human turn blocking"
        );
    }

    #[test]
    fn human_submit_multiple_enters_stay_blocked_until_last_finishes() {
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let pgid = before.live_job.expect("live_job").job_id as i32;
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );

        let (rec1_tx, rec1_rx) = std::sync::mpsc::sync_channel(1);
        term.set_test_after_human_submit_recorded_hook(Some(Box::new(move || {
            let _ = rec1_tx.try_send(());
        })));
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x\r"),
            DaemonResponse::Ok
        ));
        rec1_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first human Enter phase must be recorded");
        assert!(term.is_human_turn_blocking());

        // First Working observed, then a SECOND human Enter arrives (must reset Working evidence).
        state.test_apply_osc_status(info.id, "state=working:app=claude-code", Some(pgid));
        let (rec2_tx, rec2_rx) = std::sync::mpsc::sync_channel(1);
        term.set_test_after_human_submit_recorded_hook(Some(Box::new(move || {
            let _ = rec2_tx.try_send(());
        })));
        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"y\r"),
            DaemonResponse::Ok
        ));
        rec2_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second human Enter phase must be recorded before emitting Done");
        state.test_apply_osc_status(info.id, "state=done:app=claude-code", Some(pgid));
        let blocking_after_first_done = term.is_human_turn_blocking();

        // Only a fresh Working -> Done after the LAST Enter may clear blocking.
        state.test_apply_osc_status(info.id, "state=working:app=claude-code", Some(pgid));
        let blocking_during_second_work = term.is_human_turn_blocking();
        state.test_apply_osc_status(info.id, "state=done:app=claude-code", Some(pgid));
        let blocking_after_second_done = term.is_human_turn_blocking();
        state.shutdown();

        assert!(
            blocking_after_first_done,
            "second human Enter must reset prior Working evidence so Done does NOT unlock it"
        );
        assert!(blocking_during_second_work);
        assert!(
            !blocking_after_second_done,
            "fresh Working -> Done after the last human Enter MUST clear blocking"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn human_submit_fg_switch_to_b_during_snapshot_cannot_be_cleared_by_b() {
        use crate::loops::{LoopTabPort, QuestionState};
        use std::os::unix::fs::DirBuilderExt;

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = fs::write(self.0.join("done"), b"1");
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        static HFG_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = (0..64)
            .find_map(|_| {
                let n = HFG_SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rhfg-{}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 dir failed: {e}"),
                }
            })
            .expect("alloc private hfg dir");
        let _dir_guard = DirGuard(dir.clone());

        let state = Arc::new(DaemonState::new());
        let exe = std::env::current_exe().expect("current test exe");
        let mut opts = SpawnOptions::new(&exe, &dir)
            .args([
                "--exact",
                "daemon::tests::daemon_fg_switch_helper_entry",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RUSTERM_TEST_FG_ROLE", "leader")
            .env("RUSTERM_TEST_FG_DIR", &dir)
            .env("RUSTERM_TEST_HOME", &dir)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin");
        crate::home::Alone::alone(&mut opts);
        let info = state
            .spawn_session(SpawnSessionRequest {
                binding: crate::profiles::Binding::default(),
                workspace: "ws".into(),
                options: WireSpawnOptions::from(&opts),
                fallback: false,
                asked: None,
            })
            .expect("spawn private fg leader");
        state.set_loop_question_state(info.id, QuestionState::None);
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");

        let ready_dl = Instant::now() + Duration::from_secs(6);
        while !dir.join("ready_a").exists() && Instant::now() < ready_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dir.join("ready_a").exists(), "private job A must be ready");
        let fg_a = term
            .live_foreground_job()
            .expect("kernel foreground job A must be live");

        let (hook_hit_tx, hook_hit_rx) = std::sync::mpsc::sync_channel(1);
        let (recorded_tx, recorded_rx) = std::sync::mpsc::sync_channel(1);
        let dir_hook = dir.clone();
        let term_hook = Arc::clone(&term);
        term.set_test_before_human_submit_snapshot_hook(Some(Box::new(move || {
            // Confirm job A actually received exact `x\r` before switching to B.
            let a_dl = Instant::now() + Duration::from_secs(2);
            while fs::read(dir_hook.join("a_got.bin")).unwrap_or_default() != b"x\r"
                && Instant::now() < a_dl
            {
                thread::sleep(Duration::from_millis(5));
            }
            let a_bytes = fs::read(dir_hook.join("a_got.bin")).unwrap_or_default();
            let _ = fs::write(dir_hook.join("switch_to_b"), b"1");
            let b_dl = Instant::now() + Duration::from_secs(4);
            while !dir_hook.join("ready_b").exists() && Instant::now() < b_dl {
                thread::sleep(Duration::from_millis(5));
            }
            let ready_b = dir_hook.join("ready_b").exists();
            let fg_b = term_hook.live_foreground_job();
            let _ = hook_hit_tx.try_send((a_bytes, ready_b, fg_b));
        })));
        term.set_test_after_human_submit_recorded_hook(Some(Box::new(move || {
            let _ = recorded_tx.try_send(());
        })));

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x\r"),
            DaemonResponse::Ok
        ));
        let (a_bytes, ready_b, fg_b_opt) = hook_hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("before_human_submit_snapshot_hook must fire");
        assert!(ready_b, "helper must confirm ready_b before switch check");
        let fg_b = fg_b_opt.expect("kernel foreground job B must be live after switch");
        recorded_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("after_human_submit_recorded_hook must confirm phase committed");

        // B emits Working -> Done; B must NOT impersonate A's human turn.
        state.test_apply_osc_status(info.id, "state=working:app=claude-code", Some(fg_b.0));
        state.test_apply_osc_status(info.id, "state=done:app=claude-code", Some(fg_b.0));
        let completed_after_b = port.observe().previous_turn_completed;
        let b_bytes = fs::read(dir.join("b_got.bin")).unwrap_or_default();
        state.shutdown();

        assert_eq!(a_bytes, b"x\r", "job A must have received exact `x\\r`");
        assert_ne!(
            fg_b, fg_a,
            "job B must have a distinct (pgid, birth) from job A"
        );
        assert!(b_bytes.is_empty(), "job B must receive ZERO bytes");
        assert!(
            !completed_after_b,
            "job B Working->Done must NOT clear A's human turn after foreground switch during snapshot"
        );
    }

    #[test]
    fn human_turn_same_read_batch_working_and_done_wakes_and_delivers_once() {
        use crate::loops::{AgentStatus, FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir("human-turn-wd-batch");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_wd_batch = dir.join("allow-wd-batch");
        let wd_batch_sent = dir.join("wd-batch-sent");
        let rx_log = dir.join("pty-rx");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());

        let py = r#"
import os, select, sys, termios, time
human_p, paste_p, wd_p, wd_done_p, rx_p = sys.argv[1:6]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
edge = "─" * 80
def emit_bytes(b):
    os.write(1, b)
emit_bytes(f"\x1b[?2004h\x1b]7501;state=done:app=claude-code\x07\x1b[2J\x1b[H{edge}\r\n❯ \r\n{edge}\r\nready\x1b[2;3H".encode("utf-8"))
paste_seq = b"\x1b[200~hello loop\x1b[201~"
buf = bytearray()
human_done = False
paste_done = False
enter_done = False
wd_sent = False
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    if not wd_sent and os.path.exists(wd_p):
        wd_sent = True
        # Emit BOTH Working and Done in a SINGLE os.write so they land in one PTY read.
        emit_bytes(b"\x1b]7501;state=working:app=claude-code\x07\x1b]7501;state=done:app=claude-code\x07")
        with open(wd_done_p, "wb") as f:
            f.write(b"1")
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        buf.extend(chunk)
        with open(rx_p, "ab") as f:
            f.write(chunk)
        if not human_done and bytes(buf).startswith(b"x\r"):
            human_done = True
            with open(human_p, "wb") as f:
                f.write(b"1")
        if not paste_done and paste_seq in buf:
            paste_done = True
            with open(paste_p, "wb") as f:
                f.write(b"1")
            emit_bytes("\x1b[2;1H\x1b[K❯ hello loop\x1b[2;13H".encode("utf-8"))
        if paste_done and not enter_done:
            idx = bytes(buf).find(paste_seq)
            if idx >= 0 and b"\r" in bytes(buf)[idx + len(paste_seq):]:
                enter_done = True
                emit_bytes("\x1b]7501;state=working:app=claude-code\x07\x1b[2;1H\x1b[K❯ \x1b[2;3H".encode("utf-8"))
"#;
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            OsString::from("-c"),
            OsString::from(
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$6\"; rc=$?; exit $rc",
            ),
            OsString::from("rusterm-shell"),
            OsString::from(py),
            human_received.as_os_str().to_owned(),
            loop_paste_seen.as_os_str().to_owned(),
            allow_wd_batch.as_os_str().to_owned(),
            wd_batch_sent.as_os_str().to_owned(),
            rx_log.as_os_str().to_owned(),
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn wd-batch responder");
        let before = wait_for_responder_ready(&state, &info, true);
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-human-wd-batch".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-human-wd-batch",
            "human-wd-batch",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x\r"),
            DaemonResponse::Ok
        ));
        let hr_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() && Instant::now() < hr_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let saw_human = human_received.exists();
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let delivered_on_stale = delivered_count_in_store(&store, &loop_id);
        let paste_on_stale = loop_paste_seen.exists();
        let obs_before_wd = port.observe();
        let w_before_wd = handle.wake_count();
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );
        let audit = Arc::new(Mutex::new(None::<(u64, u64, bool, bool)>));
        let audit_cb = Arc::clone(&audit);
        term.set_test_after_read_advance_hook(Some(Box::new(
            move |seq_before, seq_after, blocking_before, blocking_after| {
                if seq_after >= seq_before.saturating_add(2) {
                    *audit_cb.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((seq_before, seq_after, blocking_before, blocking_after));
                }
            },
        )));

        // Emit Working + Done together in a single os.write (no manual wake!).
        fs::write(&allow_wd_batch, b"1").expect("allow wd batch");
        let wd_dl = Instant::now() + Duration::from_secs(2);
        while !wd_batch_sent.exists() && Instant::now() < wd_dl {
            thread::sleep(Duration::from_millis(10));
        }
        // `after_read_advance_hook` runs before `io::run`'s `drop_gone_jobs()`,
        // which backfills `leader_born` and clears `PendingVerifyClear -> Clear`.
        // Wait boundedly for `previous_turn_completed` (never manually waking).
        let clear_dl = Instant::now() + Duration::from_secs(2);
        while !port.observe().previous_turn_completed && Instant::now() < clear_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let cleared_after_jobs = port.observe().previous_turn_completed;
        let done_dl = Instant::now() + Duration::from_secs(3);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < done_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_after = port.observe();
        let wakes_after_wd = handle.wake_count();
        let delivered_final = delivered_count_in_store(&store, &loop_id);
        let same_read_audit = *audit.lock().unwrap_or_else(PoisonError::into_inner);
        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&wd_batch_sent);
        let _ = fs::remove_file(&allow_wd_batch);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_human);
        assert!(!paste_on_stale && delivered_on_stale == 0);
        assert!(!obs_before_wd.previous_turn_completed);
        assert_eq!(obs_before_wd.status, Some(AgentStatus::Done));
        let (seq_b, seq_a, blk_b, blk_a) =
            same_read_audit.expect("Working and Done must advance in a SINGLE PTY read/advance");
        assert!(
            seq_a >= seq_b.saturating_add(2),
            "single screen.advance must cover both Working and Done (before={seq_b}, after={seq_a})"
        );
        assert!(
            blk_b,
            "human_turn phase must still be waiting before the single Working->Done advance (before={blk_b}, after_advance={blk_a})"
        );
        assert!(
            cleared_after_jobs,
            "human_turn phase must clear after drop_gone_jobs/leader_born backfill (before={blk_b}, after_advance={blk_a}, wakes_before={w_before_wd}, wakes_after={wakes_after_wd})"
        );
        assert!(obs_after.report_seq >= before.report_seq + 2);
        assert_eq!(
            delivered_final, 1,
            "same-read Working->Done batch must wake scheduler and deliver once without manual wake (wakes_before={w_before_wd}, wakes_after={wakes_after_wd}, after_advance_blocking={blk_a}, cleared_after_jobs={cleared_after_jobs}, delivered={delivered_final})"
        );
    }

    #[test]
    fn human_submit_separate_esc_then_enter_arms_blocking() {
        let (state, info, capture) = spawn_raw_capture_cat_in_daemon("esc-then-enter");
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\x1b"),
            DaemonResponse::Ok
        ));
        let got_esc = capture.wait_for_len(1, Duration::from_secs(2));
        let blocking_after_esc = term.is_human_turn_blocking();

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\r"),
            DaemonResponse::Ok
        ));
        let got_both = capture.wait_for_len(2, Duration::from_secs(2));
        let blocking_after_enter = term.is_human_turn_blocking();
        state.shutdown();

        assert_eq!(got_esc, b"\x1b");
        assert!(
            !blocking_after_esc,
            "standalone Escape must NOT arm human turn blocking"
        );
        assert_eq!(got_both, b"\x1b\r");
        assert!(
            blocking_after_enter,
            "independent WriteUser(CR) after an earlier separate WriteUser(ESC) MUST be treated as real human Enter, not Alt+Enter"
        );
    }

    #[test]
    fn human_submit_same_batch_alt_enter_does_not_arm() {
        let (state, info, capture) = spawn_raw_capture_cat_in_daemon("same-batch-alt-enter");
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"\x1b\r"),
            DaemonResponse::Ok
        ));
        let got = capture.wait_for_len(2, Duration::from_secs(2));
        let blocking = term.is_human_turn_blocking();
        state.shutdown();

        assert_eq!(got, b"\x1b\r");
        assert!(
            !blocking,
            "same-batch Alt+Enter (`ESC CR`) must NOT arm human turn blocking"
        );
    }

    #[test]
    fn human_submit_io_exits_boundedly_on_terminate_while_marker_queued() {
        let (state, info, _capture) = spawn_raw_capture_cat_in_daemon("submit-terminate-spin");
        let term = Arc::clone(
            state
                .get_managed(info.id)
                .expect("managed")
                .transport
                .terminal(),
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            if queued == b"x\r" {
                let _ = entered_tx.try_send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(3));
            }
        })));

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x\r"),
            DaemonResponse::Ok
        ));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued human submit must pause inside before_master_write_hook");

        // Trigger terminate while the human submit marker is still queued in `input.bytes`.
        term.terminate();
        let _ = release_tx.try_send(());

        let exit_dl = Instant::now() + Duration::from_secs(2);
        while !term.input_closed() && Instant::now() < exit_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let exited_cleanly = term.input_closed();

        // Fallback cleanup ONLY if the IO thread spun on `input.closed`/`shutdown`:
        // clear the input queue on our own synthetic terminal so `state.shutdown()`
        // stays bounded. Never treat fallback cleanup as test success.
        if !exited_cleanly {
            term.test_close_input();
        }
        state.shutdown();

        assert!(
            exited_cleanly,
            "IO thread must close input and exit write loop boundedly when terminate() races with a queued human submit marker (no infinite continue spin)"
        );
    }

    #[test]
    fn human_turn_completion_emits_single_status_changed_event() {
        use crate::loops::{AgentStatus, LoopTabPort};

        let (dir, store_path) = alloc_private_loop_store_dir("human-turn-status-dedupe");
        let human_received = dir.join("human-received");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let allow_working = dir.join("allow-working");
        let allow_done = dir.join("allow-done");
        let rx_log = dir.join("pty-rx");
        let state = Arc::new(DaemonState::new());
        let (info, _before) = spawn_human_turn_responder_in_daemon(
            &state,
            &human_received,
            &loop_paste_seen,
            &allow_working,
            &allow_done,
            &rx_log,
            "conv-human-status-dedupe",
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let status_events = Arc::new(AtomicU64::new(0));
        let status_events_cb = Arc::clone(&status_events);
        let target_id = info.id;
        state.add_event_listener(Arc::new(move |ev| {
            if let DaemonEvent::StatusChanged { id, .. } = ev {
                if id == target_id {
                    status_events_cb.fetch_add(1, Ordering::AcqRel);
                }
            }
        }));

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x\r"),
            DaemonResponse::Ok
        ));
        let hr_dl = Instant::now() + Duration::from_secs(2);
        while !human_received.exists() && Instant::now() < hr_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let saw_human = human_received.exists();
        let blocked_after_cr = !port.observe().previous_turn_completed;

        // Allow same-job Working, wait for its StatusChanged event, then let
        // `status_limiter` settle past STATUS_INTERVAL before recording baseline.
        let before_work_ev = status_events.load(Ordering::Acquire);
        fs::write(&allow_working, b"1").expect("allow working");
        let work_dl = Instant::now() + Duration::from_secs(2);
        while (port.observe().status != Some(AgentStatus::Working)
            || status_events.load(Ordering::Acquire) == before_work_ev)
            && Instant::now() < work_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_work = port.observe();
        let after_work_ev = status_events.load(Ordering::Acquire);
        let settle_dl = Instant::now() + STATUS_INTERVAL.saturating_mul(2);
        while Instant::now() < settle_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let baseline = status_events.load(Ordering::Acquire);

        // Allow same-job Done: human phase clears, visible Done, and across 3
        // STATUS_INTERVALs exactly ONE additional StatusChanged event is emitted.
        fs::write(&allow_done, b"1").expect("allow done");
        let clear_dl = Instant::now() + Duration::from_secs(2);
        while (!port.observe().previous_turn_completed
            || port.observe().status != Some(AgentStatus::Done))
            && Instant::now() < clear_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_done = port.observe();
        let observe_dl = Instant::now() + STATUS_INTERVAL.saturating_mul(3);
        while Instant::now() < observe_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let added_events = status_events
            .load(Ordering::Acquire)
            .saturating_sub(baseline);

        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_done);
        let _ = fs::remove_file(&allow_working);
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&human_received);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(saw_human);
        assert!(blocked_after_cr);
        assert_eq!(obs_work.status, Some(AgentStatus::Working));
        assert!(
            after_work_ev > before_work_ev,
            "Working transition must emit a StatusChanged event before settling baseline (before={before_work_ev}, after={after_work_ev})"
        );
        assert!(obs_done.previous_turn_completed);
        assert_eq!(obs_done.status, Some(AgentStatus::Done));
        assert_eq!(
            added_events, 1,
            "human turn completion must emit exactly ONE StatusChanged event across 3 STATUS_INTERVALs (got {added_events})"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn human_submit_fg_aba_a_to_b_to_a_stays_unknown_even_after_a_working_done() {
        use crate::loops::{LoopTabPort, QuestionState};
        use std::os::unix::fs::DirBuilderExt;

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = fs::write(self.0.join("done"), b"1");
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        static HFG_ABA_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = (0..64)
            .find_map(|_| {
                let n = HFG_ABA_SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rhfg-aba-{}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 dir failed: {e}"),
                }
            })
            .expect("alloc private hfg aba dir");
        let _dir_guard = DirGuard(dir.clone());

        let state = Arc::new(DaemonState::new());
        let exe = std::env::current_exe().expect("current test exe");
        let mut opts = SpawnOptions::new(&exe, &dir)
            .args([
                "--exact",
                "daemon::tests::daemon_fg_switch_helper_entry",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RUSTERM_TEST_FG_ROLE", "leader")
            .env("RUSTERM_TEST_FG_DIR", &dir)
            .env("RUSTERM_TEST_HOME", &dir)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin");
        crate::home::Alone::alone(&mut opts);
        let info = state
            .spawn_session(SpawnSessionRequest {
                binding: crate::profiles::Binding::default(),
                workspace: "ws".into(),
                options: WireSpawnOptions::from(&opts),
                fallback: false,
                asked: None,
            })
            .expect("spawn private fg leader");
        state.set_loop_question_state(info.id, QuestionState::None);
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");

        let ready_dl = Instant::now() + Duration::from_secs(6);
        while !dir.join("ready_a").exists() && Instant::now() < ready_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dir.join("ready_a").exists(), "private job A must be ready");
        let fg_a = term
            .live_foreground_job()
            .expect("kernel foreground job A must be live");

        let (hook_hit_tx, hook_hit_rx) = std::sync::mpsc::sync_channel(1);
        let (recorded_tx, recorded_rx) = std::sync::mpsc::sync_channel(1);
        let dir_hook = dir.clone();
        let term_hook = Arc::clone(&term);
        term.set_test_before_human_submit_snapshot_hook(Some(Box::new(move || {
            let a_dl = Instant::now() + Duration::from_secs(2);
            while fs::read(dir_hook.join("a_got.bin")).unwrap_or_default() != b"x\r"
                && Instant::now() < a_dl
            {
                thread::sleep(Duration::from_millis(5));
            }
            let a_bytes = fs::read(dir_hook.join("a_got.bin")).unwrap_or_default();
            let _ = fs::write(dir_hook.join("switch_to_b"), b"1");
            let b_dl = Instant::now() + Duration::from_secs(4);
            while !dir_hook.join("ready_b").exists() && Instant::now() < b_dl {
                thread::sleep(Duration::from_millis(5));
            }
            let ready_b = dir_hook.join("ready_b").exists();
            let fg_b = term_hook.live_foreground_job();
            let _ = hook_hit_tx.try_send((a_bytes, ready_b, fg_b));
        })));
        term.set_test_after_human_submit_recorded_hook(Some(Box::new(move || {
            let _ = recorded_tx.try_send(());
        })));

        assert!(matches!(
            state.test_dispatch_write_user(info.id, b"x\r"),
            DaemonResponse::Ok
        ));
        let (a_bytes, ready_b, fg_b_opt) = hook_hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("before_human_submit_snapshot_hook must fire");
        assert!(ready_b, "helper must confirm ready_b after switch A -> B");
        let fg_b = fg_b_opt.expect("kernel foreground job B must be live");
        recorded_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("after_human_submit_recorded_hook must confirm phase committed");

        // B emits Working -> Done; must NOT clear A's human turn.
        state.test_apply_osc_status(info.id, "state=working:app=claude-code", Some(fg_b.0));
        state.test_apply_osc_status(info.id, "state=done:app=claude-code", Some(fg_b.0));
        let completed_after_b = port.observe().previous_turn_completed;
        let b_bytes = fs::read(dir.join("b_got.bin")).unwrap_or_default();

        // Switch foreground BACK to still-alive job A (`B -> A`).
        fs::write(dir.join("switch_to_a"), b"1").expect("request switch back to A");
        let back_dl = Instant::now() + Duration::from_secs(4);
        while !dir.join("ready_a_back").exists() && Instant::now() < back_dl {
            thread::sleep(Duration::from_millis(5));
        }
        let ready_a_back = dir.join("ready_a_back").exists();
        let fg_a_back = term.live_foreground_job();

        // A emits fresh Working -> Done. Because pre_job (A) != post_job (B)
        // across the human submit write, the turn is UNKNOWN and even A's fresh
        // Working -> Done MUST NOT clear it.
        state.test_apply_osc_status(info.id, "state=working:app=claude-code", Some(fg_a.0));
        state.test_apply_osc_status(info.id, "state=done:app=claude-code", Some(fg_a.0));
        let completed_after_a_return = port.observe().previous_turn_completed;
        state.shutdown();

        assert_eq!(a_bytes, b"x\r", "job A must have received exact `x\\r`");
        assert_ne!(
            fg_b, fg_a,
            "job B must have a distinct (pgid, birth) from job A"
        );
        assert!(b_bytes.is_empty(), "job B must receive ZERO bytes");
        assert!(
            !completed_after_b,
            "job B Working->Done must NOT clear A's human turn"
        );
        assert!(
            ready_a_back,
            "helper must confirm ready_a_back after switching B -> A"
        );
        assert_eq!(
            fg_a_back,
            Some(fg_a),
            "switched-back foreground job must be the exact same still-alive job A"
        );
        assert!(
            !completed_after_a_return,
            "pre_job (A) != post_job (B) makes this human turn UNKNOWN; even A's fresh Working->Done must NOT clear it"
        );
    }

    fn run_queued_paste_status_change_case(
        label: &'static str,
        osc_body: &'static str,
        expected: crate::loops::AgentStatus,
    ) {
        use crate::loops::{FileLoopStore, LoopStore, LoopTabPort, QuestionState};

        let (dir, store_path) = alloc_private_loop_store_dir(label);
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let before_job = before.live_job.expect("live_job");
        let pgid = before_job.job_id as i32;
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| Some(format!("conv-{label}")))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let conv = format!("conv-{label}");
        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            &conv,
            label,
            60_000,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let saw_span = Arc::new(AtomicBool::new(false));
        let saw_span_cb = Arc::clone(&saw_span);
        let saw_queued = Arc::new(Mutex::new(Vec::new()));
        let saw_queued_cb = Arc::clone(&saw_queued);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_queued_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_span_cb.store(true, Ordering::Release);
            }
            let _ = entered_tx.try_send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before = term.test_input_typed();
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("guarded paste must reach before_master_write_hook");

        // Same job/generation, QuestionState::None, no stop: raw status transitions
        // to Working/Blocked while the guarded paste is queued.
        state.test_apply_osc_status(info.id, osc_body, Some(pgid));
        let obs_changed = port.observe();
        assert_eq!(obs_changed.live_job, Some(before_job));
        assert_eq!(obs_changed.question, QuestionState::None);
        assert_eq!(obs_changed.status, Some(expected));
        assert!(obs_changed.report_seq > before.report_seq);

        let _ = release_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let delivered = delivered_count_in_store(&store, &loop_id);
        let typed_after = term.test_input_typed();
        let seq_after = port.observe().report_seq;
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_bytes = saw_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "{label}: scheduler must return to parked state after queued paste refusal"
        );
        assert!(saw_span.load(Ordering::Acquire));
        assert_eq!(queued_bytes, b"\x1b[200~hello loop\x1b[201~");
        assert_eq!(
            delivered, 0,
            "{label}: queued paste must not deliver after same-job status became {expected:?}"
        );
        assert_eq!(
            typed_after, typed_before,
            "{label}: queued guarded paste must write ZERO bytes after same-job status became {expected:?}"
        );
        assert_eq!(seq_after, obs_changed.report_seq);
        assert!(lock_free);
    }

    fn run_queued_enter_status_change_case(
        label: &'static str,
        osc_body: &'static str,
        expected: crate::loops::AgentStatus,
    ) {
        use crate::loops::{
            AttemptOutcome, FileLoopStore, LoopEngine, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir(label);
        let file_store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        let before_job = before.live_job.expect("live_job");
        let pgid = before_job.job_id as i32;
        let sub = state.register_subscriber();
        state.set_asking(vec![]);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| Some(format!("conv-{label}")))),
        );
        let managed = state.get_managed(info.id).expect("managed");
        let term = Arc::clone(managed.transport.terminal());
        let port = state.loop_tab_port(info.id).expect("port");
        let conv = format!("conv-{label}");
        let loop_id = seed_single_due_loop(
            &file_store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            &conv,
            label,
            60_000,
        );

        let (save2_tx, save2_rx) = std::sync::mpsc::sync_channel(1);
        let (save2_rel_tx, save2_rel_rx) = std::sync::mpsc::sync_channel(1);
        let paused_store = Arc::new(PauseNthSaveStore::new(
            file_store.clone(),
            2,
            save2_tx,
            save2_rel_rx,
        ));
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = Arc::clone(&paused_store) as Arc<dyn LoopStore>;
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        clock.set_ms(60_000);
        handle.wake();
        save2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must pause at pre-Enter save #2 after paste succeeded");

        let (cr_entered_tx, cr_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (cr_rel_tx, cr_rel_rx) = std::sync::mpsc::sync_channel(1);
        let saw_cr_span = Arc::new(AtomicBool::new(false));
        let saw_cr_span_cb = Arc::clone(&saw_cr_span);
        let saw_cr = Arc::new(Mutex::new(Vec::new()));
        let saw_cr_cb = Arc::clone(&saw_cr);
        let term_cb = Arc::clone(&term);
        term.set_test_before_master_write_hook(Some(Box::new(move |queued| {
            *saw_cr_cb.lock().unwrap_or_else(PoisonError::into_inner) = queued.to_vec();
            if term_cb.test_guard_span_count() > 0 {
                saw_cr_span_cb.store(true, Ordering::Release);
            }
            let _ = cr_entered_tx.try_send(());
            let _ = cr_rel_rx.recv_timeout(Duration::from_secs(3));
        })));

        let typed_before_cr = term.test_input_typed();
        let _ = save2_rel_tx.try_send(());
        cr_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued CR must reach before_master_write_hook");

        state.test_apply_osc_status(info.id, osc_body, Some(pgid));
        let obs_changed = port.observe();
        assert_eq!(obs_changed.live_job, Some(before_job));
        assert_eq!(obs_changed.question, QuestionState::None);
        assert_eq!(obs_changed.status, Some(expected));
        assert!(obs_changed.report_seq > before.report_seq);

        let _ = cr_rel_tx.try_send(());
        let parked_after = handle.wait_until_parked(Duration::from_secs(2));
        handle.stop_and_join();

        let typed_after = term.test_input_typed();
        let lock_free = state.try_acquire_loop_delivery_lock(info.id).is_some();
        let queued_cr = saw_cr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let raw_loaded = file_store
            .load()
            .expect("reload snapshot after queued CR status change");
        let raw_delivered = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .map_or(0, |r| {
                r.attempts
                    .iter()
                    .filter(|a| a.outcome == AttemptOutcome::Delivered)
                    .count()
            });
        let raw_has_unknown = raw_loaded
            .snapshot
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .is_some_and(|r| {
                r.attempts
                    .iter()
                    .any(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
            });
        let mut recovered = LoopEngine::new();
        recovered
            .recover_after_restart(raw_loaded.snapshot)
            .expect("recover snapshot after queued CR status change");
        let pending_review = recovered.get(&loop_id).expect("loop").pending_review;
        let next_wake = recovered.next_wake_ms(120_000);
        state.remove_subscriber(&sub);
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            parked_after,
            "{label}: scheduler must return to parked state after queued CR refusal"
        );
        assert!(saw_cr_span.load(Ordering::Acquire));
        assert_eq!(queued_cr, b"\r");
        assert_eq!(
            typed_after, typed_before_cr,
            "{label}: queued CR must write ZERO bytes after same-job status became {expected:?}"
        );
        assert_eq!(raw_delivered, 0);
        assert!(raw_has_unknown && pending_review && next_wake.is_none());
        assert!(lock_free);
    }

    #[test]
    fn queued_paste_refused_when_same_job_becomes_working() {
        run_queued_paste_status_change_case(
            "qstat-paste-work",
            "state=working:app=claude-code",
            crate::loops::AgentStatus::Working,
        );
    }

    #[test]
    fn queued_paste_refused_when_same_job_becomes_blocked() {
        run_queued_paste_status_change_case(
            "qstat-paste-blk",
            "state=blocked:app=claude-code",
            crate::loops::AgentStatus::Blocked,
        );
    }

    #[test]
    fn queued_enter_held_unknown_when_same_job_becomes_working() {
        run_queued_enter_status_change_case(
            "qstat-cr-work",
            "state=working:app=claude-code",
            crate::loops::AgentStatus::Working,
        );
    }

    #[test]
    fn queued_enter_held_unknown_when_same_job_becomes_blocked() {
        run_queued_enter_status_change_case(
            "qstat-cr-blk",
            "state=blocked:app=claude-code",
            crate::loops::AgentStatus::Blocked,
        );
    }

    #[test]
    fn scheduler_wakes_and_delivers_once_when_bracketed_paste_turns_on_without_osc() {
        use crate::loops::{
            AgentStatus, BoxState, FileLoopStore, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("wake-bp-on");
        let allow_bp = dir.join("allow-bp");
        let allow_echo = dir.join("allow-echo");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());

        let py = r#"
import os, select, sys, termios, time
allow_bp_p, paste_p, echo_p = sys.argv[1:4]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
edge = "─" * 80
def emit(s):
    os.write(1, s.encode("utf-8"))
# Start Done with empty box and bracketed paste OFF.
emit(f"\x1b]7501;state=done:app=claude-code\x07\x1b[2J\x1b[H{edge}\r\n❯ \r\n{edge}\r\nready\x1b[2;3H")
paste_seq = b"\x1b[200~hello loop\x1b[201~"
buf = bytearray()
bp_sent = False
paste_done = False
echo_done = False
enter_done = False
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    if not bp_sent and os.path.exists(allow_bp_p):
        bp_sent = True
        # Emit ONLY DECSET 2004h (zero new OSC status report).
        emit("\x1b[?2004h")
    if paste_done and not echo_done and os.path.exists(echo_p):
        echo_done = True
        emit("\x1b[2;1H\x1b[K❯ hello loop\x1b[2;13H")
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        buf.extend(chunk)
        if not paste_done and paste_seq in buf:
            paste_done = True
            with open(paste_p, "wb") as f:
                f.write(b"1")
            if os.path.exists(echo_p):
                echo_done = True
                emit("\x1b[2;1H\x1b[K❯ hello loop\x1b[2;13H")
        if echo_done and not enter_done:
            idx = bytes(buf).find(paste_seq)
            if idx >= 0 and b"\r" in bytes(buf)[idx + len(paste_seq):]:
                enter_done = True
                emit("\x1b]7501;state=working:app=claude-code\x07\x1b[2;1H\x1b[K❯ \x1b[2;3H")
"#;
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            OsString::from("-c"),
            OsString::from(
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\" \"$3\" \"$4\"; rc=$?; exit $rc",
            ),
            OsString::from("rusterm-shell"),
            OsString::from(py),
            allow_bp.as_os_str().to_owned(),
            loop_paste_seen.as_os_str().to_owned(),
            allow_echo.as_os_str().to_owned(),
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn bp-off responder");
        let port = state.loop_tab_port(info.id).expect("port");
        let ready_dl = Instant::now() + Duration::from_secs(4);
        let before = loop {
            let obs = port.observe();
            if obs.live_job.is_some()
                && obs.status == Some(AgentStatus::Done)
                && matches!(obs.box_state, BoxState::Empty)
                && !obs.bracketed_paste
            {
                break obs;
            }
            assert!(
                Instant::now() < ready_dl,
                "timed out waiting for bp-off responder ready (obs={obs:?})"
            );
            thread::sleep(Duration::from_millis(10));
        };
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-wake-bp-on".to_owned()))),
        );
        let pre_obs = port.observe();
        assert_eq!(pre_obs.question, QuestionState::None);
        assert_eq!(pre_obs.conversation_id.as_deref(), Some("conv-wake-bp-on"));
        assert!(matches!(pre_obs.box_state, BoxState::Empty));
        assert!(pre_obs.live_job.is_some());

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-wake-bp-on",
            "wake-bp-on",
            60_000,
        );

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        assert_parked_wait_snapshot(&store, &loop_id);
        let parked_snap = store.load().expect("load bp-off wait snapshot").snapshot;
        let parked_rec = parked_snap
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .expect("seeded loop");
        assert_eq!(
            parked_rec.waiting_reason.as_deref(),
            Some("終端未啟用安全貼上模式")
        );

        let w_parked = handle.wake_count();
        thread::sleep(Duration::from_millis(120));
        let spin_wakes = handle.wake_count().saturating_sub(w_parked);

        // Turn bracketed paste ON with NO new OSC status report, NO manual wake, NO clock advance.
        // Keep `allow_echo` closed until enabled state and unchanged raw seq/job are verified.
        fs::write(&allow_bp, b"1").expect("enable bracketed paste");
        let bp_dl = Instant::now() + Duration::from_secs(2);
        while !port.observe().bracketed_paste && Instant::now() < bp_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_bp = port.observe();
        fs::write(&allow_echo, b"1").expect("release echo gate");

        let deliver_dl = Instant::now() + Duration::from_secs(2);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < deliver_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let delivered_final = delivered_count_in_store(&store, &loop_id);
        let wakes_after = handle.wake_count();
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&allow_bp);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            spin_wakes, 0,
            "scheduler must not spin while bracketed paste is off"
        );
        assert!(obs_bp.bracketed_paste);
        assert_eq!(obs_bp.live_job, before.live_job);
        assert_eq!(obs_bp.status, Some(AgentStatus::Done));
        assert_eq!(obs_bp.report_seq, before.report_seq);
        assert_eq!(
            delivered_final, 1,
            "turning bracketed paste ON without OSC must wake scheduler and deliver once (w_parked={w_parked}, wakes_after={wakes_after})"
        );
        assert!(seq_after > before.report_seq);
    }

    #[test]
    fn scheduler_wakes_and_delivers_once_when_raw_idle_replaces_ack_idle() {
        use crate::loops::{
            AgentStatus, BoxState, FileLoopStore, LoopStore, LoopTabPort, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("wake-raw-idle");
        let allow_raw_idle = dir.join("allow-raw-idle");
        let allow_echo = dir.join("allow-echo");
        let loop_paste_seen = dir.join("loop-paste-seen");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());

        let py = r#"
import os, select, sys, termios, time
allow_idle_p, paste_p, echo_p = sys.argv[1:4]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
edge = "─" * 80
def emit(s):
    os.write(1, s.encode("utf-8"))
emit(f"\x1b[?2004h\x1b]7501;state=done:app=claude-code\x07\x1b[2J\x1b[H{edge}\r\n❯ \r\n{edge}\r\nready\x1b[2;3H")
paste_seq = b"\x1b[200~hello loop\x1b[201~"
buf = bytearray()
idle_sent = False
paste_done = False
echo_done = False
enter_done = False
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    if not idle_sent and os.path.exists(allow_idle_p):
        idle_sent = True
        emit("\x1b]7501;state=idle:app=claude-code\x07")
    if paste_done and not echo_done and os.path.exists(echo_p):
        echo_done = True
        emit("\x1b[2;1H\x1b[K❯ hello loop\x1b[2;13H")
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        buf.extend(chunk)
        if not paste_done and paste_seq in buf:
            paste_done = True
            with open(paste_p, "wb") as f:
                f.write(b"1")
            if os.path.exists(echo_p):
                echo_done = True
                emit("\x1b[2;1H\x1b[K❯ hello loop\x1b[2;13H")
        if echo_done and not enter_done:
            idx = bytes(buf).find(paste_seq)
            if idx >= 0 and b"\r" in bytes(buf)[idx + len(paste_seq):]:
                enter_done = True
                emit("\x1b]7501;state=working:app=claude-code\x07\x1b[2;1H\x1b[K❯ \x1b[2;3H")
"#;
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            OsString::from("-c"),
            OsString::from(
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\" \"$3\" \"$4\"; rc=$?; exit $rc",
            ),
            OsString::from("rusterm-shell"),
            OsString::from(py),
            allow_raw_idle.as_os_str().to_owned(),
            loop_paste_seen.as_os_str().to_owned(),
            allow_echo.as_os_str().to_owned(),
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn raw-idle responder");
        let before = wait_for_responder_ready(&state, &info, true);
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-wake-raw-idle".to_owned()))),
        );
        let port = state.loop_tab_port(info.id).expect("port");
        let ack_resp = dispatch_request(&state, DaemonRequest::AcknowledgeStatus { id: info.id });
        assert!(matches!(ack_resp, DaemonResponse::Ok));
        let obs_ack = port.observe();
        assert_eq!(obs_ack.question, QuestionState::None);
        assert_eq!(
            obs_ack.conversation_id.as_deref(),
            Some("conv-wake-raw-idle")
        );
        assert_eq!(obs_ack.live_job, before.live_job);
        assert_eq!(obs_ack.status, Some(AgentStatus::Idle));
        assert!(obs_ack.status_from_ack);
        assert!(matches!(obs_ack.box_state, BoxState::Empty));

        let loop_id = seed_single_due_loop(
            &store,
            &before.channel,
            &before.profile,
            &before.tab_id,
            "conv-wake-raw-idle",
            "wake-raw-idle",
            60_000,
        );
        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        assert_parked_wait_snapshot(&store, &loop_id);
        let parked_snap = store.load().expect("load ack-idle wait snapshot").snapshot;
        let parked_rec = parked_snap
            .records
            .iter()
            .find(|r| r.id == loop_id)
            .expect("seeded loop");
        assert_eq!(
            parked_rec.waiting_reason.as_deref(),
            Some("等待前景代理新的完成回報")
        );

        // Settle any pending initial Ack/ready notification before measuring no-spin.
        let settle_dl = Instant::now() + STATUS_INTERVAL.saturating_mul(2);
        while Instant::now() < settle_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.wait_until_parked(Duration::from_secs(2)));

        let w_parked = handle.wake_count();
        thread::sleep(Duration::from_millis(120));
        let spin_wakes = handle.wake_count().saturating_sub(w_parked);

        // Same job emits real raw Idle (UI stays Idle -> Idle; no manual wake, no clock move).
        // Keep `allow_echo` closed until the exact raw Idle snapshot is observed.
        fs::write(&allow_raw_idle, b"1").expect("emit raw idle");
        let idle_dl = Instant::now() + Duration::from_secs(2);
        while (port.observe().status_from_ack || port.observe().report_seq == before.report_seq)
            && Instant::now() < idle_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_raw_idle = port.observe();
        fs::write(&allow_echo, b"1").expect("release echo gate");

        let deliver_dl = Instant::now() + Duration::from_secs(2);
        while delivered_count_in_store(&store, &loop_id) == 0 && Instant::now() < deliver_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let delivered_final = delivered_count_in_store(&store, &loop_id);
        let wakes_after = handle.wake_count();
        let seq_after = port.observe().report_seq;
        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&loop_paste_seen);
        let _ = fs::remove_file(&allow_echo);
        let _ = fs::remove_file(&allow_raw_idle);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(
            spin_wakes, 0,
            "scheduler must not spin on ack-synthesized Idle"
        );
        assert_eq!(obs_raw_idle.live_job, before.live_job);
        assert_eq!(obs_raw_idle.status, Some(AgentStatus::Idle));
        assert!(!obs_raw_idle.status_from_ack);
        assert!(obs_raw_idle.report_seq > before.report_seq);
        assert_eq!(
            delivered_final, 1,
            "real raw Idle replacing ack Idle must wake scheduler and deliver once (w_parked={w_parked}, wakes_after={wakes_after})"
        );
        assert!(seq_after > obs_raw_idle.report_seq);
    }

    #[test]
    fn scheduler_reevaluates_and_delivers_b_when_second_gate_stops_a_on_conv_switch() {
        use crate::loops::{
            AttemptOutcome, CallerContext, FileLoopStore, LoopBinding, LoopEngine, LoopStore,
            NewLoopSpec, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("wake-second-stop-b");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let (state, info, before) = spawn_empty_claude_tui_in_daemon();
        state.set_loop_question_state(info.id, QuestionState::None);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(move |_job| {
                // First observation returns conv-a (so loop A gets Allow and loop B
                // waits serially); second observation (A's second gate) switches to conv-b.
                let n = calls_cb.fetch_add(1, Ordering::AcqRel) + 1;
                if n == 1 {
                    Some("conv-a".to_owned())
                } else {
                    Some("conv-b".to_owned())
                }
            })),
        );

        let caller = CallerContext {
            channel: before.channel.clone(),
            profile: before.profile.clone(),
            verified: true,
        };
        let mut seed = LoopEngine::new();
        let a = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-a".into(),
                    },
                    label: "loop-a".into(),
                    prompt: "hello loop".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add a");
        let b = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: LoopBinding {
                        channel: before.channel.clone(),
                        profile: before.profile.clone(),
                        tab_id: before.tab_id.clone(),
                        conversation_id: "conv-b".into(),
                    },
                    label: "loop-b".into(),
                    prompt: "hello loop".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add b");
        store.save(&seed.snapshot()).expect("seed a and b");

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);
        let b_dl = Instant::now() + Duration::from_secs(1);
        while delivered_count_in_store(&store, &b.id) == 0 && Instant::now() < b_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let calls_seen = calls.load(Ordering::Acquire);
        let parked_after_b = handle.wait_until_parked(Duration::from_secs(2));
        let settle_dl = Instant::now() + STATUS_INTERVAL.saturating_mul(2);
        while Instant::now() < settle_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let w_settled = handle.wake_count();
        thread::sleep(Duration::from_millis(120));
        let post_b_spin = handle.wake_count().saturating_sub(w_settled);
        let b_delivered_settled = delivered_count_in_store(&store, &b.id);
        handle.stop_and_join();

        let snap = store.load().expect("reload snapshot").snapshot;
        let rec_a = snap.records.iter().find(|r| r.id == a.id).expect("rec a");
        let rec_b = snap.records.iter().find(|r| r.id == b.id).expect("rec b");
        let a_stopped = rec_a.paused_individual
            && rec_a.waiting_reason.as_deref() == Some("分頁對話已變更")
            && rec_a.attempts.len() == 1
            && rec_a.attempts[0].outcome == AttemptOutcome::Stopped;
        let a_delivered = rec_a
            .attempts
            .iter()
            .filter(|att| att.outcome == AttemptOutcome::Delivered)
            .count();
        let b_delivered = rec_b
            .attempts
            .iter()
            .filter(|att| att.outcome == AttemptOutcome::Delivered)
            .count();
        state.shutdown();
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(
            calls_seen >= 2,
            "conversation producer must be called at least twice (first conv-a, then conv-b)"
        );
        assert!(
            a_stopped && a_delivered == 0,
            "loop A must Stop at second gate without delivering (attempts={:?})",
            rec_a.attempts
        );
        assert_eq!(
            b_delivered, 1,
            "loop B must be re-evaluated and delivered once after loop A stops on conv-b"
        );
        assert!(
            parked_after_b,
            "scheduler must settle back to parked after loop B delivery"
        );
        assert_eq!(
            post_b_spin, 0,
            "scheduler must not busy-spin after loop B delivery"
        );
        assert_eq!(
            b_delivered_settled, 1,
            "loop B must not be delivered more than once after settling"
        );
    }

    #[test]
    fn scheduler_does_not_wake_for_bracketed_paste_when_tab_hold_blocks_first_gate() {
        use crate::loops::{
            AgentStatus, AttemptOutcome, AttemptSource, BoxState, CallerContext, FileLoopStore,
            LoopBinding, LoopEngine, LoopStore, LoopTabPort, NewLoopSpec, QuestionState,
        };

        let (dir, store_path) = alloc_private_loop_store_dir("wake-hold-bp");
        let allow_bp_off = dir.join("allow-bp-off");
        let allow_bp_on = dir.join("allow-bp-on");
        let rx_log = dir.join("rx-bytes.bin");
        let store = Arc::new(FileLoopStore::new(&store_path));
        let state = Arc::new(DaemonState::new());

        let py = r#"
import os, select, sys, termios, time
off_p, on_p, rx_p = sys.argv[1:4]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
edge = "─" * 80
def emit(s):
    os.write(1, s.encode("utf-8"))
# Start Done with empty box and bracketed paste ON.
emit(f"\x1b[?2004h\x1b]7501;state=done:app=claude-code\x07\x1b[2J\x1b[H{edge}\r\n❯ \r\n{edge}\r\nready\x1b[2;3H")
bp_off_sent = False
bp_on_sent = False
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    if not bp_off_sent and os.path.exists(off_p):
        bp_off_sent = True
        # Emit ONLY DECSET 2004l (zero new OSC status report).
        emit("\x1b[?2004l")
    if bp_off_sent and not bp_on_sent and os.path.exists(on_p):
        bp_on_sent = True
        # Emit ONLY DECSET 2004h (zero new OSC status report).
        emit("\x1b[?2004h")
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        with open(rx_p, "ab") as f:
            f.write(chunk)
"#;
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            OsString::from("-c"),
            OsString::from(
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\" \"$3\" \"$4\"; rc=$?; exit $rc",
            ),
            OsString::from("rusterm-shell"),
            OsString::from(py),
            allow_bp_off.as_os_str().to_owned(),
            allow_bp_on.as_os_str().to_owned(),
            rx_log.as_os_str().to_owned(),
        ]);
        options.alone();
        let info = state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn hold-bp responder");
        let port = state.loop_tab_port(info.id).expect("port");
        let ready_dl = Instant::now() + Duration::from_secs(4);
        let before = loop {
            let obs = port.observe();
            if obs.live_job.is_some()
                && obs.status == Some(AgentStatus::Done)
                && matches!(obs.box_state, BoxState::Empty)
                && obs.bracketed_paste
            {
                break obs;
            }
            assert!(
                Instant::now() < ready_dl,
                "timed out waiting for hold-bp responder ready (obs={obs:?})"
            );
            thread::sleep(Duration::from_millis(10));
        };
        state.set_loop_question_state(info.id, QuestionState::None);
        state.set_loop_conversation_producer(
            info.id,
            Some(Arc::new(|_job| Some("conv-wake-hold-bp".to_owned()))),
        );
        let pre_obs = port.observe();
        assert_eq!(pre_obs.question, QuestionState::None);
        assert_eq!(
            pre_obs.conversation_id.as_deref(),
            Some("conv-wake-hold-bp")
        );
        assert!(matches!(pre_obs.box_state, BoxState::Empty));
        assert!(pre_obs.bracketed_paste);
        assert_eq!(pre_obs.status, Some(AgentStatus::Done));
        assert_eq!(pre_obs.live_job, before.live_job);

        let caller = CallerContext {
            channel: pre_obs.channel.clone(),
            profile: pre_obs.profile.clone(),
            verified: true,
        };
        let binding = LoopBinding {
            channel: pre_obs.channel.clone(),
            profile: pre_obs.profile.clone(),
            tab_id: pre_obs.tab_id.clone(),
            conversation_id: "conv-wake-hold-bp".into(),
        };
        let mut seed = LoopEngine::new();
        let a = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding: binding.clone(),
                    label: "hold-a".into(),
                    prompt: "hello a".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add loop a");
        let b = seed
            .add(
                &caller,
                NewLoopSpec {
                    binding,
                    label: "hold-b".into(),
                    prompt: "hello b".into(),
                    interval_ms: 60_000,
                },
                0,
            )
            .expect("add loop b");
        // Legitimately persist an InFlight attempt for A without sending any bytes,
        // simulating a crash right before paste while B remains active.
        let _ticket = seed
            .begin_delivery(&a.id, AttemptSource::Scheduled, &pre_obs, 60_000, &*store)
            .expect("persist legitimate InFlight for loop A");
        drop(seed);

        // Turn bracketed paste OFF with zero new OSC reports before attaching scheduler.
        fs::write(&allow_bp_off, b"1").expect("disable bracketed paste");
        let off_dl = Instant::now() + Duration::from_secs(2);
        while port.observe().bracketed_paste && Instant::now() < off_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_off = port.observe();
        assert!(!obs_off.bracketed_paste);
        assert_eq!(obs_off.live_job, pre_obs.live_job);
        assert_eq!(obs_off.status, Some(AgentStatus::Done));
        assert_eq!(obs_off.report_seq, pre_obs.report_seq);
        assert_eq!(obs_off.question, QuestionState::None);

        let clock = Arc::new(FakeLoopClock::new(0));
        let sched_store: Arc<dyn LoopStore> = store.clone();
        let handle = state.attach_loop_scheduler(sched_store, clock.clone());
        run_due_cycle_and_assert_parked(&handle, &clock, 60_000);

        let snap_blocked = store.load().expect("load blocked snapshot").snapshot;
        let rec_a_blocked = snap_blocked
            .records
            .iter()
            .find(|r| r.id == a.id)
            .expect("rec a");
        let rec_b_blocked = snap_blocked
            .records
            .iter()
            .find(|r| r.id == b.id)
            .expect("rec b");
        let hold_blocked = snap_blocked
            .tab_holds
            .iter()
            .find(|h| {
                h.channel == pre_obs.channel
                    && h.profile == pre_obs.profile
                    && h.tab_id == pre_obs.tab_id
            })
            .cloned();
        let obs_blocked = port.observe();

        // Settle any pending initial notification across two STATUS_INTERVALs and re-park.
        let settle_dl = Instant::now() + STATUS_INTERVAL.saturating_mul(2);
        while Instant::now() < settle_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let parked_before_bp = handle.wait_until_parked(Duration::from_secs(2));
        let wakes_before = handle.wake_count();
        let typed_before = port.session.transport.terminal().test_input_typed();
        let seq_before = obs_blocked.report_seq;

        // Turn bracketed paste back ON (DECSET 2004h only; no OSC, no manual wake/clock).
        fs::write(&allow_bp_on, b"1").expect("re-enable bracketed paste");
        let on_dl = Instant::now() + Duration::from_secs(2);
        while !port.observe().bracketed_paste && Instant::now() < on_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let obs_on = port.observe();

        // Wait across a bounded full output limiter interval so any spurious watch fires.
        let after_dl = Instant::now()
            + STATUS_INTERVAL
                .saturating_mul(2)
                .max(Duration::from_millis(120));
        while Instant::now() < after_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let wakes_after = handle.wake_count();
        let typed_after = port.session.transport.terminal().test_input_typed();
        let obs_after = port.observe();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let snap_after = store.load().expect("load post-bp snapshot").snapshot;
        let rec_a_after = snap_after
            .records
            .iter()
            .find(|r| r.id == a.id)
            .expect("rec a after");
        let rec_b_after = snap_after
            .records
            .iter()
            .find(|r| r.id == b.id)
            .expect("rec b after");

        handle.stop_and_join();
        state.shutdown();
        let _ = fs::remove_file(&rx_log);
        let _ = fs::remove_file(&allow_bp_on);
        let _ = fs::remove_file(&allow_bp_off);
        let _ = fs::remove_file(&store_path);
        let _ = fs::remove_dir(&dir);

        assert!(rec_a_blocked.pending_review);
        assert_eq!(
            rec_a_blocked.attempts.last().map(|att| att.outcome),
            Some(AttemptOutcome::UnknownAfterCrash)
        );
        let hold_blocked = hold_blocked.expect("recovered tab hold for loop A");
        assert_eq!(hold_blocked.loop_id, a.id);
        assert_eq!(hold_blocked.expected_job, pre_obs.live_job);

        assert!(!rec_b_blocked.paused_individual);
        assert!(!rec_b_blocked.paused_by_global);
        assert!(!rec_b_blocked.pending_review);
        assert!(rec_b_blocked.attempts.is_empty());
        assert_eq!(rec_b_blocked.next_due_ms, 60_000);
        assert_eq!(rec_b_blocked.orig_due_ms, Some(60_000));
        assert_eq!(rec_b_blocked.missed_count, 1);
        assert_eq!(
            rec_b_blocked.waiting_reason.as_deref(),
            Some("此分頁有待查投遞（不重送）")
        );

        assert_eq!(obs_blocked.question, QuestionState::None);
        assert_eq!(obs_blocked.status, Some(AgentStatus::Done));
        assert!(!obs_blocked.bracketed_paste);
        assert_eq!(obs_blocked.live_job, pre_obs.live_job);
        assert_eq!(obs_blocked.report_seq, pre_obs.report_seq);
        assert!(
            parked_before_bp,
            "scheduler must be parked before toggling bracketed paste ON"
        );

        assert!(obs_on.bracketed_paste);
        assert_eq!(obs_on.live_job, pre_obs.live_job);
        assert_eq!(obs_on.report_seq, seq_before);
        assert_eq!(obs_on.status, Some(AgentStatus::Done));
        assert_eq!(obs_on.question, QuestionState::None);
        assert_eq!(obs_after.live_job, pre_obs.live_job);
        assert_eq!(obs_after.report_seq, seq_before);

        assert_eq!(
            wakes_after, wakes_before,
            "toggling bracketed paste ON while blocked by tab hold must not wake scheduler"
        );
        assert_eq!(typed_after, typed_before);
        assert!(
            rx_bytes.is_empty(),
            "no bytes may be sent while blocked by tab hold (got {rx_bytes:?})"
        );
        assert_eq!(snap_after.tab_holds, snap_blocked.tab_holds);
        assert!(rec_b_after.attempts.is_empty());
        assert_eq!(
            rec_b_after.waiting_reason.as_deref(),
            Some("此分頁有待查投遞（不重送）")
        );
        assert!(rec_a_after.pending_review);
        assert_eq!(rec_a_after.attempts, rec_a_blocked.attempts);
    }

    fn send_raw_daemon_json_line(socket: &Path, req: &serde_json::Value) -> serde_json::Value {
        use std::io::{BufRead, BufReader, Write};

        let mut stream = UnixStream::connect(socket).expect("connect private daemon socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set write timeout");
        let mut line = serde_json::to_vec(req).expect("serialize JSON request");
        line.push(b'\n');
        stream.write_all(&line).expect("write JSON request");
        stream.flush().expect("flush JSON request");
        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        let n = reader.read_line(&mut resp_line).expect("read JSON reply");
        assert!(n > 0, "daemon closed connection without replying");
        serde_json::from_str(resp_line.trim()).expect("parse JSON reply")
    }

    fn spawn_wire_capture_session(
        state: &Arc<DaemonState>,
        rx_log: &Path,
        banner: &str,
    ) -> SessionInfo {
        let py = r#"
import os, select, sys, termios, time
rx_path, banner = sys.argv[1:3]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
if banner:
    os.write(1, banner.encode("utf-8"))
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        with open(rx_path, "ab") as f:
            f.write(chunk)
"#;
        let mut options = SpawnOptions::new("/bin/sh", "/tmp").args([
            OsString::from("-c"),
            OsString::from(
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\" \"$3\"; rc=$?; exit $rc",
            ),
            OsString::from("rusterm-shell"),
            OsString::from(py),
            rx_log.as_os_str().to_owned(),
            OsString::from(banner),
        ]);
        options.alone();
        state
            .spawn_session(SpawnSessionRequest::from_options(
                "ws".into(),
                options,
                false,
            ))
            .expect("spawn private wire capture responder")
    }

    fn wait_wire_capture_ready(
        state: &Arc<DaemonState>,
        id: SessionId,
        expect_claude: bool,
    ) -> crate::loops::TabObservation {
        use crate::loops::LoopTabPort;

        let port = state.loop_tab_port(id).expect("port");
        let session = state.get_managed(id).expect("managed session");
        let ready_dl = Instant::now() + Duration::from_secs(4);
        loop {
            let obs = port.observe();
            let snap = session.transport.snapshot();
            let (_, status) = session.transport.program_status();
            let app = status.as_ref().and_then(|s| s.app.as_deref());
            let mode_ok = if expect_claude {
                app == Some("claude-code") && obs.bracketed_paste
            } else {
                app.is_none() && !obs.bracketed_paste
            };
            if mode_ok && snap.text().contains("READY") && obs.previous_turn_completed {
                return obs;
            }
            assert!(
                Instant::now() < ready_dl,
                "timed out waiting for wire capture ready (expect_claude={expect_claude}, app={app:?}, bp={}, prev_done={}, text={:?})",
                obs.bracketed_paste,
                obs.previous_turn_completed,
                snap.text()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn wire_hello_advertises_supports_human_command_steps() {
        let (dir, _unused) = alloc_private_loop_store_dir("wire-hello-hcs");
        let sock = dir.join("pty.sock");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let resp = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "hello",
                "client_protocol": DAEMON_PROTOCOL_VERSION,
            }),
        );
        server.shutdown();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(resp["kind"], "hello", "unexpected hello reply: {resp}");
        assert_eq!(
            resp["supports_human_command_steps"], true,
            "hello must independently advertise supports_human_command_steps=true (got {resp})"
        );
    }

    #[test]
    fn wire_write_human_command_steps_claude_three_steps_and_barrier() {
        use crate::loops::LoopTabPort;

        let (dir, _unused) = alloc_private_loop_store_dir("wire-hcs-claude");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info = spawn_wire_capture_session(server.state(), &rx_log, banner);
        let obs_before = wait_wire_capture_ready(server.state(), info.id, true);
        let port = server.state().loop_tab_port(info.id).expect("port");
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let paste = b"\x1b[200~echo ok\x1b[201~";
        let expected = b"!\x1b[200~echo ok\x1b[201~\r";
        let resp = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(paste)],
                    [20, "DQ=="],
                ],
            }),
        );
        let rx_dl = Instant::now() + Duration::from_secs(2);
        while fs::read(&rx_log).unwrap_or_default().len() < expected.len() && Instant::now() < rx_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let obs_after = port.observe();
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            obs_before.previous_turn_completed,
            "initial previous_turn_completed must be true before submitted CR"
        );
        assert_eq!(
            resp["kind"], "ok",
            "valid 3-step Claude write_human_command_steps must succeed (got {resp})"
        );
        assert_eq!(rx_bytes, expected, "exact 3-step bytes must reach PTY");
        assert_eq!(
            seq_after,
            seq_before + 3,
            "each successful non-empty step must increment user_input_seq by 1"
        );
        assert!(
            !obs_after.previous_turn_completed,
            "submitted CR must arm human_turn_blocking fresh-completion barrier"
        );
    }

    #[test]
    fn wire_write_human_command_steps_plain_single_step_and_barrier() {
        use crate::loops::LoopTabPort;

        let (dir, _unused) = alloc_private_loop_store_dir("wire-hcs-plain");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let info = spawn_wire_capture_session(server.state(), &rx_log, "READY\r\n");
        let obs_before = wait_wire_capture_ready(server.state(), info.id, false);
        let port = server.state().loop_tab_port(info.id).expect("port");
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let expected = b"echo ok\r";
        let resp = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, BASE64.encode(expected)],
                ],
            }),
        );
        let rx_dl = Instant::now() + Duration::from_secs(2);
        while fs::read(&rx_log).unwrap_or_default().len() < expected.len() && Instant::now() < rx_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let obs_after = port.observe();
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            obs_before.previous_turn_completed,
            "initial previous_turn_completed must be true before submitted CR"
        );
        assert_eq!(
            resp["kind"], "ok",
            "valid single-step plain write_human_command_steps must succeed (got {resp})"
        );
        assert_eq!(rx_bytes, expected, "exact single-step bytes must reach PTY");
        assert_eq!(
            seq_after,
            seq_before + 1,
            "single successful non-empty step must increment user_input_seq by 1"
        );
        assert!(
            !obs_after.previous_turn_completed,
            "submitted CR must arm human_turn_blocking fresh-completion barrier"
        );
    }

    #[test]
    fn wire_write_human_command_steps_busy_rejects_without_buffering_or_replay() {
        let (dir, _unused) = alloc_private_loop_store_dir("wire-hcs-busy");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info = spawn_wire_capture_session(server.state(), &rx_log, banner);
        let _obs_before = wait_wire_capture_ready(server.state(), info.id, true);
        let guard = server
            .state()
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire loop delivery lock");
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let paste = b"\x1b[200~echo busy\x1b[201~";
        let resp = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(paste)],
                    [20, "DQ=="],
                ],
            }),
        );
        drop(guard);

        let sentinel = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "write_user",
                "id": info.id,
                "bytes_b64": BASE64.encode(b"h"),
            }),
        );
        let rx_dl = Instant::now() + Duration::from_secs(2);
        while !fs::read(&rx_log).unwrap_or_default().contains(&b'h') && Instant::now() < rx_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(
            resp["kind"], "error",
            "busy lock must reject write_human_command_steps (got {resp})"
        );
        let msg = resp["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("busy"),
            "busy rejection must return an explicit busy error, not unknown variant (got {resp})"
        );
        assert_eq!(sentinel["kind"], "ok");
        assert_eq!(
            rx_bytes, b"h",
            "rejected write_human_command_steps must not buffer or replay on unlock"
        );
        assert_eq!(seq_after, seq_before + 1);
    }

    #[test]
    fn wire_write_human_command_steps_rejects_malformed_shapes_with_zero_prefix_bytes() {
        let (dir, _unused) = alloc_private_loop_store_dir("wire-hcs-invalid");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info = spawn_wire_capture_session(server.state(), &rx_log, banner);
        let _obs_before = wait_wire_capture_ready(server.state(), info.id, true);
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let paste = b"\x1b[200~echo bad\x1b[201~";
        let mut oversized_paste = Vec::with_capacity(crate::terminal::INPUT_LIMIT + 1);
        oversized_paste.extend_from_slice(b"\x1b[200~");
        oversized_paste.resize(crate::terminal::INPUT_LIMIT + 1 - b"\x1b[201~".len(), b'a');
        oversized_paste.extend_from_slice(b"\x1b[201~");
        assert_eq!(oversized_paste.len(), crate::terminal::INPUT_LIMIT + 1);
        let invalid_cases = vec![
            // Bad final step (not CR) after valid '!' and paste.
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(paste)],
                    [20, BASE64.encode(b"X")],
                ],
            }),
            // Illegal delay on step 2 (not 35ms).
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [36, BASE64.encode(paste)],
                    [20, "DQ=="],
                ],
            }),
            // Bounded illegal delay must still be rejected immediately without sleeping.
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [100, BASE64.encode(paste)],
                    [20, "DQ=="],
                ],
            }),
            // Illegal delay on step 3 (not 20ms).
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(paste)],
                    [21, "DQ=="],
                ],
            }),
            // Unsupported step counts (0, 2, 4).
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [],
            }),
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(paste)],
                ],
            }),
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(paste)],
                    [20, "DQ=="],
                    [0, "DQ=="],
                ],
            }),
            // Valid 3-step Claude bracketed-paste shape exceeding INPUT_LIMIT by 1 byte.
            serde_json::json!({
                "op": "write_human_command_steps",
                "id": info.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(oversized_paste)],
                    [20, "DQ=="],
                ],
            }),
        ];
        let mut responses = Vec::new();
        for case in &invalid_cases {
            let started = Instant::now();
            let resp = send_raw_daemon_json_line(&sock, case);
            responses.push((resp, started.elapsed()));
        }
        let sentinel = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "write_user",
                "id": info.id,
                "bytes_b64": BASE64.encode(b"Z"),
            }),
        );
        let rx_dl = Instant::now() + Duration::from_secs(2);
        while !fs::read(&rx_log).unwrap_or_default().contains(&b'Z') && Instant::now() < rx_dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        for (i, (resp, elapsed)) in responses.iter().enumerate() {
            assert_eq!(
                resp["kind"], "error",
                "invalid case {i} must be rejected (got {resp})"
            );
            let msg = resp["message"].as_str().unwrap_or("");
            assert!(
                !msg.contains("unknown variant"),
                "invalid case {i} must be rejected by validation, not unknown variant (got {resp})"
            );
            assert!(
                *elapsed < Duration::from_secs(1),
                "invalid case {i} must fail immediately without sleeping (took {elapsed:?})"
            );
        }
        assert_eq!(sentinel["kind"], "ok");
        assert_eq!(
            rx_bytes, b"Z",
            "invalid write_human_command_steps cases must write zero prefix bytes"
        );
        assert_eq!(seq_after, seq_before + 1);
    }

    #[test]
    fn wire_write_human_command_steps_rejects_invalid_claude_payload_contents() {
        use crate::loops::LoopTabPort;

        let (dir, _unused) = alloc_private_loop_store_dir("wire-hcs-bad-claude");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info = spawn_wire_capture_session(server.state(), &rx_log, banner);
        let obs_before = wait_wire_capture_ready(server.state(), info.id, true);
        let port = server.state().loop_tab_port(info.id).expect("port");
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;

        let invalid_middle_payloads: Vec<(&str, Vec<u8>)> = vec![
            ("non-utf8", b"\x1b[200~\xff\xfe\x1b[201~".to_vec()),
            ("empty-markers", b"\x1b[200~\x1b[201~".to_vec()),
            ("truncated-open", b"\x1b[200~echo ok".to_vec()),
            ("missing-open", b"echo ok\x1b[201~".to_vec()),
            (
                "nested-open",
                b"\x1b[200~\x1b[200~echo ok\x1b[201~".to_vec(),
            ),
            (
                "extra-close",
                b"\x1b[200~echo a\x1b[201~b\x1b[201~".to_vec(),
            ),
            (
                "embedded-raw-lf",
                b"\x1b[200~echo a\necho b\x1b[201~".to_vec(),
            ),
            ("embedded-esc", b"\x1b[200~echo a\x1bX\x1b[201~".to_vec()),
            ("embedded-etx", b"\x1b[200~echo a\x03\x1b[201~".to_vec()),
        ];
        let mut results = Vec::new();
        for (name, mid) in &invalid_middle_payloads {
            let resp = send_raw_daemon_json_line(
                &sock,
                &serde_json::json!({
                    "op": "write_human_command_steps",
                    "id": info.id,
                    "steps": [
                        [0, "IQ=="],
                        [35, BASE64.encode(mid)],
                        [20, "DQ=="],
                    ],
                }),
            );
            results.push((*name, resp));
        }
        let seq_mid = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let obs_mid = port.observe();
        let sentinel = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "write_user",
                "id": info.id,
                "bytes_b64": BASE64.encode(b"Z"),
            }),
        );
        let dl = Instant::now() + Duration::from_secs(2);
        while !fs::read(&rx_log).unwrap_or_default().contains(&b'Z') && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert!(obs_before.previous_turn_completed);
        for (name, resp) in &results {
            assert_eq!(
                resp["kind"], "error",
                "invalid Claude payload {name} must be rejected (got {resp})"
            );
            assert!(
                !resp["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("unknown variant"),
                "invalid Claude payload {name} must fail validation, not unknown variant"
            );
        }
        assert_eq!(seq_mid, seq_before, "rejected payloads must not bump seq");
        assert!(
            obs_mid.previous_turn_completed,
            "rejected payloads must not arm human_turn_blocking barrier"
        );
        assert_eq!(sentinel["kind"], "ok");
        assert_eq!(rx_bytes, b"Z", "zero prefix bytes before sentinel");
    }

    #[test]
    fn wire_write_human_command_steps_rejects_invalid_plain_payload_contents() {
        use crate::loops::LoopTabPort;

        let (dir, _unused) = alloc_private_loop_store_dir("wire-hcs-bad-plain");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let info = spawn_wire_capture_session(server.state(), &rx_log, "READY\r\n");
        let obs_before = wait_wire_capture_ready(server.state(), info.id, false);
        let port = server.state().loop_tab_port(info.id).expect("port");
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;

        let invalid_single_steps: Vec<(&str, Vec<u8>)> = vec![
            ("only-cr", b"\r".to_vec()),
            ("non-utf8", b"\xff\xfe\r".to_vec()),
            ("whitespace-only-cr", b"   \r".to_vec()),
            ("empty-bracketed-cr", b"\x1b[200~\x1b[201~\r".to_vec()),
        ];
        let mut results = Vec::new();
        for (name, bytes) in &invalid_single_steps {
            let resp = send_raw_daemon_json_line(
                &sock,
                &serde_json::json!({
                    "op": "write_human_command_steps",
                    "id": info.id,
                    "steps": [
                        [0, BASE64.encode(bytes)],
                    ],
                }),
            );
            results.push((*name, resp));
        }
        let seq_mid = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let obs_mid = port.observe();
        let sentinel = send_raw_daemon_json_line(
            &sock,
            &serde_json::json!({
                "op": "write_user",
                "id": info.id,
                "bytes_b64": BASE64.encode(b"Z"),
            }),
        );
        let dl = Instant::now() + Duration::from_secs(2);
        while !fs::read(&rx_log).unwrap_or_default().contains(&b'Z') && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert!(obs_before.previous_turn_completed);
        for (name, resp) in &results {
            assert_eq!(
                resp["kind"], "error",
                "invalid plain payload {name} must be rejected (got {resp})"
            );
        }
        assert_eq!(seq_mid, seq_before);
        assert!(obs_mid.previous_turn_completed);
        assert_eq!(sentinel["kind"], "ok");
        assert_eq!(rx_bytes, b"Z");
    }

    fn wait_wire_capture_ready_mode(
        state: &Arc<DaemonState>,
        id: SessionId,
        expect_claude: bool,
        expect_bp: bool,
    ) -> crate::loops::TabObservation {
        use crate::loops::LoopTabPort;

        let port = state.loop_tab_port(id).expect("port");
        let session = state.get_managed(id).expect("managed session");
        let ready_dl = Instant::now() + Duration::from_secs(4);
        loop {
            let obs = port.observe();
            let snap = session.transport.snapshot();
            let (_, status) = session.transport.program_status();
            let app = status.as_ref().and_then(|s| s.app.as_deref());
            let app_ok = if expect_claude {
                app == Some("claude-code")
            } else {
                app.is_none()
            };
            if app_ok
                && obs.bracketed_paste == expect_bp
                && snap.text().contains("READY")
                && obs.previous_turn_completed
            {
                return obs;
            }
            assert!(
                Instant::now() < ready_dl,
                "timed out waiting for wire capture ready (expect_claude={expect_claude}, expect_bp={expect_bp}, app={app:?}, bp={}, prev_done={}, text={:?})",
                obs.bracketed_paste,
                obs.previous_turn_completed,
                snap.text()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn wire_write_human_command_steps_accepts_valid_utf8_multiline_and_plain_utf8() {
        let (dir_c, _u1) = alloc_private_loop_store_dir("wire-hcs-utf8-c");
        let sock_c = dir_c.join("pty.sock");
        let rx_c = dir_c.join("rx.bin");
        let srv_c = DaemonServer::start(&sock_c).expect("start claude daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info_c = spawn_wire_capture_session(srv_c.state(), &rx_c, banner);
        wait_wire_capture_ready(srv_c.state(), info_c.id, true);
        let paste_c = crate::input::paste("echo 一\necho 二", true);
        let paste_cr = crate::input::paste("echo a\necho b", true);
        assert_eq!(paste_cr, b"\x1b[200~echo a\recho b\x1b[201~");
        let mut expected_c = vec![b'!'];
        expected_c.extend_from_slice(&paste_c);
        expected_c.push(b'\r');
        let mut expected_cr = vec![b'!'];
        expected_cr.extend_from_slice(&paste_cr);
        expected_cr.push(b'\r');
        let resp_c = send_raw_daemon_json_line(
            &sock_c,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info_c.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(&paste_c)],
                    [20, "DQ=="],
                ],
            }),
        );
        let resp_cr = send_raw_daemon_json_line(
            &sock_c,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info_c.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(&paste_cr)],
                    [20, "DQ=="],
                ],
            }),
        );
        let total_c = expected_c.len() + expected_cr.len();
        let dl_c = Instant::now() + Duration::from_secs(2);
        while fs::read(&rx_c).unwrap_or_default().len() < total_c && Instant::now() < dl_c {
            thread::sleep(Duration::from_millis(10));
        }
        srv_c.shutdown();
        let got_c = fs::read(&rx_c).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir_c);

        let (dir_p, _u2) = alloc_private_loop_store_dir("wire-hcs-utf8-p");
        let sock_p = dir_p.join("pty.sock");
        let rx_p = dir_p.join("rx.bin");
        let srv_p = DaemonServer::start(&sock_p).expect("start plain daemon");
        let info_p = spawn_wire_capture_session(srv_p.state(), &rx_p, "READY\r\n");
        wait_wire_capture_ready(srv_p.state(), info_p.id, false);
        let mut expected_p = crate::input::paste("echo 中文", false);
        expected_p.push(b'\r');
        let resp_p = send_raw_daemon_json_line(
            &sock_p,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info_p.id,
                "steps": [
                    [0, BASE64.encode(&expected_p)],
                ],
            }),
        );
        let dl_p = Instant::now() + Duration::from_secs(2);
        while fs::read(&rx_p).unwrap_or_default().len() < expected_p.len() && Instant::now() < dl_p
        {
            thread::sleep(Duration::from_millis(10));
        }
        srv_p.shutdown();
        let got_p = fs::read(&rx_p).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir_p);

        assert_eq!(
            resp_c["kind"], "ok",
            "valid UTF-8 multiline Claude paste must succeed (got {resp_c})"
        );
        assert_eq!(
            resp_cr["kind"], "ok",
            "valid CR-normalized multiline Claude paste must succeed (got {resp_cr})"
        );
        let mut want_c = expected_c;
        want_c.extend_from_slice(&expected_cr);
        assert_eq!(got_c, want_c);
        assert_eq!(
            resp_p["kind"], "ok",
            "valid UTF-8 plain command must succeed (got {resp_p})"
        );
        assert_eq!(got_p, expected_p);
    }

    #[test]
    fn wire_write_human_command_steps_accepts_cross_bp_combinations() {
        // Claude Code with bracketed paste OFF: 3 steps with plain paste middle.
        let (dir_cb, _u1) = alloc_private_loop_store_dir("wire-hcs-c-bpoff");
        let sock_cb = dir_cb.join("pty.sock");
        let rx_cb = dir_cb.join("rx.bin");
        let srv_cb = DaemonServer::start(&sock_cb).expect("start claude bp-off daemon");
        let info_cb = spawn_wire_capture_session(
            srv_cb.state(),
            &rx_cb,
            "\x1b]7501;app=claude-code:state=done\x07READY\r\n",
        );
        wait_wire_capture_ready_mode(srv_cb.state(), info_cb.id, true, false);
        let paste_cb = crate::input::paste("echo a", false);
        let mut expected_cb = vec![b'!'];
        expected_cb.extend_from_slice(&paste_cb);
        expected_cb.push(b'\r');
        let resp_cb = send_raw_daemon_json_line(
            &sock_cb,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info_cb.id,
                "steps": [
                    [0, "IQ=="],
                    [35, BASE64.encode(&paste_cb)],
                    [20, "DQ=="],
                ],
            }),
        );
        let dl_cb = Instant::now() + Duration::from_secs(2);
        while fs::read(&rx_cb).unwrap_or_default().len() < expected_cb.len()
            && Instant::now() < dl_cb
        {
            thread::sleep(Duration::from_millis(10));
        }
        srv_cb.shutdown();
        let got_cb = fs::read(&rx_cb).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir_cb);

        // Non-Claude with bracketed paste ON: 1 step with BP-wrapped paste + CR.
        let (dir_pb, _u2) = alloc_private_loop_store_dir("wire-hcs-p-bpon");
        let sock_pb = dir_pb.join("pty.sock");
        let rx_pb = dir_pb.join("rx.bin");
        let srv_pb = DaemonServer::start(&sock_pb).expect("start plain bp-on daemon");
        let info_pb = spawn_wire_capture_session(srv_pb.state(), &rx_pb, "\x1b[?2004hREADY\r\n");
        wait_wire_capture_ready_mode(srv_pb.state(), info_pb.id, false, true);
        let mut expected_pb = crate::input::paste("echo a", true);
        expected_pb.push(b'\r');
        let resp_pb = send_raw_daemon_json_line(
            &sock_pb,
            &serde_json::json!({
                "op": "write_human_command_steps",
                "id": info_pb.id,
                "steps": [
                    [0, BASE64.encode(&expected_pb)],
                ],
            }),
        );
        let dl_pb = Instant::now() + Duration::from_secs(2);
        while fs::read(&rx_pb).unwrap_or_default().len() < expected_pb.len()
            && Instant::now() < dl_pb
        {
            thread::sleep(Duration::from_millis(10));
        }
        srv_pb.shutdown();
        let got_pb = fs::read(&rx_pb).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir_pb);

        assert_eq!(
            resp_cb["kind"], "ok",
            "Claude BP-off 3-step plain paste must succeed (got {resp_cb})"
        );
        assert_eq!(got_cb, expected_cb);
        assert_eq!(
            resp_pb["kind"], "ok",
            "non-Claude BP-on 1-step wrapped paste+CR must succeed (got {resp_pb})"
        );
        assert_eq!(got_pb, expected_pb);
    }

    #[test]
    fn direct_daemon_transport_hcs_busy_rejects_without_buffering_or_replay() {
        use crate::daemon_client::{DaemonClient, DaemonSessionTransport};
        use crate::transport::SessionTransport;

        let (dir, _unused) = alloc_private_loop_store_dir("direct-hcs-busy");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info = spawn_wire_capture_session(server.state(), &rx_log, banner);
        wait_wire_capture_ready(server.state(), info.id, true);
        let client = Arc::new(DaemonClient::connect(&sock).expect("connect daemon"));
        let transport = DaemonSessionTransport::new(client, info.id);
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;

        let guard = server
            .state()
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire loop delivery lock");
        let done_calls = Arc::new(Mutex::new(Vec::new()));
        let done_cb = Arc::clone(&done_calls);
        let paste = crate::input::paste("echo busy", true);
        let res = transport.write_human_command_checked(
            paste.len(),
            Box::new(move |_| {
                vec![
                    (Duration::ZERO, b"!".to_vec()),
                    (Duration::from_millis(35), paste),
                    (Duration::from_millis(20), b"\r".to_vec()),
                ]
            }),
            Box::new(move |ok| done_cb.lock().unwrap().push(ok)),
        );
        transport
            .write_user(b"k")
            .expect("ordinary write_user must buffer while busy");
        let rx_while_locked = fs::read(&rx_log).unwrap_or_default();
        drop(guard);

        let dl = Instant::now() + Duration::from_secs(2);
        while !fs::read(&rx_log).unwrap_or_default().contains(&b'k') && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        let done = done_calls.lock().unwrap().clone();
        assert!(
            res.is_err(),
            "direct write_human_command_checked must reject when delivery lock is busy (res={res:?}, done={done:?}, rx_while_locked={rx_while_locked:?}, rx_bytes={rx_bytes:?}, seq_before={seq_before}, seq_after={seq_after})"
        );
        assert_eq!(done, vec![false]);
        assert!(
            rx_while_locked.is_empty(),
            "zero bytes may reach PTY while locked (got {rx_while_locked:?})"
        );
        assert_eq!(
            rx_bytes, b"k",
            "command bytes must not be buffered or replayed; only ordinary key 'k' may replay"
        );
        assert_eq!(seq_after, seq_before + 1);
    }

    #[test]
    fn direct_daemon_transport_hcs_unheld_sends_exact_steps_and_empty_noop() {
        use crate::daemon_client::{DaemonClient, DaemonSessionTransport};
        use crate::loops::LoopTabPort;
        use crate::transport::SessionTransport;

        let (dir, _unused) = alloc_private_loop_store_dir("direct-hcs-ok");
        let sock = dir.join("pty.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&sock).expect("start private daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info = spawn_wire_capture_session(server.state(), &rx_log, banner);
        let obs_before = wait_wire_capture_ready(server.state(), info.id, true);
        let port = server.state().loop_tab_port(info.id).expect("port");
        let client = Arc::new(DaemonClient::connect(&sock).expect("connect daemon"));
        let transport = DaemonSessionTransport::new(client, info.id);
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;

        let empty_done = Arc::new(Mutex::new(Vec::new()));
        let empty_cb = Arc::clone(&empty_done);
        let empty_res = transport.write_human_command_checked(
            0,
            Box::new(|_| Vec::new()),
            Box::new(move |ok| empty_cb.lock().unwrap().push(ok)),
        );
        let seq_after_empty = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let obs_after_empty = port.observe();

        let paste = crate::input::paste("echo ok", true);
        let mut expected = vec![b'!'];
        expected.extend_from_slice(&paste);
        expected.push(b'\r');
        let ok_done = Arc::new(Mutex::new(Vec::new()));
        let ok_cb = Arc::clone(&ok_done);
        let ok_res = transport.write_human_command_checked(
            paste.len(),
            Box::new(move |_| {
                vec![
                    (Duration::ZERO, b"!".to_vec()),
                    (Duration::from_millis(35), paste),
                    (Duration::from_millis(20), b"\r".to_vec()),
                ]
            }),
            Box::new(move |ok| ok_cb.lock().unwrap().push(ok)),
        );
        let dl = Instant::now() + Duration::from_secs(2);
        while fs::read(&rx_log).unwrap_or_default().len() < expected.len() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        let obs_after = port.observe();
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert!(obs_before.previous_turn_completed);
        assert!(empty_res.is_ok());
        assert_eq!(*empty_done.lock().unwrap(), vec![false]);
        assert_eq!(seq_after_empty, seq_before);
        assert!(obs_after_empty.previous_turn_completed);

        assert!(ok_res.is_ok());
        assert_eq!(*ok_done.lock().unwrap(), vec![true]);
        assert_eq!(rx_bytes, expected);
        assert_eq!(seq_after, seq_before + 3);
        assert!(!obs_after.previous_turn_completed);
    }

    #[test]
    fn direct_daemon_transport_hcs_legacy_hello_false_refuses_without_writes() {
        use crate::daemon_client::{DaemonClient, DaemonSessionTransport};
        use crate::transport::SessionTransport;
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let (dir, _unused) = alloc_private_loop_store_dir("direct-hcs-legacy");
        let real = dir.join("real.sock");
        let proxy_sock = dir.join("proxy.sock");
        let rx_log = dir.join("rx.bin");
        let server = DaemonServer::start(&real).expect("start private daemon");
        let banner = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004hREADY\r\n";
        let info = spawn_wire_capture_session(server.state(), &rx_log, banner);
        wait_wire_capture_ready(server.state(), info.id, true);
        let seq_before = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;

        let stop = Arc::new(AtomicBool::new(false));
        let wu_count = Arc::new(AtomicUsize::new(0));
        let hcs_count = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&proxy_sock).expect("bind private proxy");
        listener.set_nonblocking(true).expect("nonblocking proxy");
        let real_bg = real.clone();
        let stop_bg = Arc::clone(&stop);
        let wu_bg = Arc::clone(&wu_count);
        let hcs_bg = Arc::clone(&hcs_count);
        let proxy = thread::spawn(move || {
            let mut workers = Vec::new();
            let dl = Instant::now() + Duration::from_secs(10);
            while !stop_bg.load(Ordering::Acquire) && Instant::now() < dl {
                match listener.accept() {
                    Ok((c, _)) => {
                        let Ok(s) = UnixStream::connect(&real_bg) else {
                            break;
                        };
                        let _ = c.set_nonblocking(false);
                        let _ = s.set_nonblocking(false);
                        let _ = c.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = c.set_write_timeout(Some(Duration::from_secs(2)));
                        let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                        let stop_w = Arc::clone(&stop_bg);
                        let wu_w = Arc::clone(&wu_bg);
                        let hcs_w = Arc::clone(&hcs_bg);
                        workers.push(thread::spawn(move || {
                            let (Ok(cr), Ok(sr)) = (c.try_clone(), s.try_clone()) else {
                                return;
                            };
                            let (mut cr, mut sr) = (BufReader::new(cr), BufReader::new(sr));
                            let (mut cw, mut sw) = (c, s);
                            let (mut req, mut ans) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < dl {
                                req.clear();
                                ans.clear();
                                match cr.read_line(&mut req) {
                                    Ok(0) => return,
                                    Ok(_) => {}
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => return,
                                }
                                if req.contains(r#""op":"write_user""#) {
                                    wu_w.fetch_add(1, Ordering::SeqCst);
                                } else if req.contains(r#""op":"write_human_command_steps""#) {
                                    hcs_w.fetch_add(1, Ordering::SeqCst);
                                }
                                if sw.write_all(req.as_bytes()).is_err() {
                                    return;
                                }
                                loop {
                                    if stop_w.load(Ordering::Acquire) || Instant::now() >= dl {
                                        return;
                                    }
                                    match sr.read_line(&mut ans) {
                                        Ok(0) => return,
                                        Ok(_) => break,
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                            ) =>
                                        {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                }
                                if req.contains(r#""op":"hello""#) {
                                    ans = ans.replace(
                                        r#""supports_human_command_steps":true"#,
                                        r#""supports_human_command_steps":false"#,
                                    );
                                }
                                if cw.write_all(ans.as_bytes()).is_err() {
                                    return;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            stop_bg.store(true, Ordering::Release);
            for w in workers {
                let _ = w.join();
            }
        });
        struct ProxyGuard {
            stop: Arc<AtomicBool>,
            handle: Option<thread::JoinHandle<()>>,
        }
        impl Drop for ProxyGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
        let mut _pg = ProxyGuard {
            stop: Arc::clone(&stop),
            handle: Some(proxy),
        };

        let client = Arc::new(DaemonClient::connect(&proxy_sock).expect("connect proxy"));
        let transport = DaemonSessionTransport::new(client, info.id);
        let done_calls = Arc::new(Mutex::new(Vec::new()));
        let done_cb = Arc::clone(&done_calls);
        let paste = crate::input::paste("echo legacy", true);
        let res = transport.write_human_command_checked(
            paste.len(),
            Box::new(move |_| {
                vec![
                    (Duration::ZERO, b"!".to_vec()),
                    (Duration::from_millis(35), paste),
                    (Duration::from_millis(20), b"\r".to_vec()),
                ]
            }),
            Box::new(move |ok| done_cb.lock().unwrap().push(ok)),
        );
        let seq_after = server
            .state()
            .get_session_info(info.id)
            .expect("session info")
            .user_input_seq;
        drop(transport);
        _pg.stop.store(true, Ordering::Release);
        if let Some(h) = _pg.handle.take() {
            let _ = h.join();
        }
        server.shutdown();
        let rx_bytes = fs::read(&rx_log).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        let done = done_calls.lock().unwrap().clone();
        let wu = wu_count.load(Ordering::SeqCst);
        let hcs = hcs_count.load(Ordering::SeqCst);
        assert!(
            res.is_err(),
            "direct write_human_command_checked must refuse when supports_human_command_steps=false (res={res:?}, done={done:?}, wu={wu}, hcs={hcs}, rx_bytes={rx_bytes:?}, seq_before={seq_before}, seq_after={seq_after})"
        );
        assert_eq!(done, vec![false]);
        assert_eq!(wu, 0);
        assert_eq!(hcs, 0);
        assert!(rx_bytes.is_empty());
        assert_eq!(seq_after, seq_before);
    }
}
