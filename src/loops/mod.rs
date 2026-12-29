//! Same-conversation tab loops (#398): pure model, controllable clock,
//! unified safety gate, attempt ledger, and `0600` atomic store.
//!
//! Batch 1 TDD RED scaffold: defines the minimal public contract and returns
//! [`LoopError::Unimplemented`] until implementation begins after RED review.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Minimum allowed loop interval (1 minute).
pub const MIN_INTERVAL_MS: u64 = 60_000;
/// Maximum loops allowed on a single tab.
pub const MAX_LOOPS_PER_TAB: usize = 20;
/// Maximum UTF-8 byte length for a same-conversation typed prompt.
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;

/// Permanent 4-part binding for a same-conversation loop.
///
/// The foreground `live_job` (with generation) is NOT part of this permanent
/// binding; it is checked per single delivery attempt from pre-paste through
/// Enter.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LoopBinding {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub conversation_id: String,
}

/// Foreground job identity with generation to catch PID/job reuse mid-delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobIdentity {
    pub job_id: u32,
    pub generation: u64,
}

/// Single-use opaque delivery ticket minted only after full gate pass and
/// durable `InFlight` attempt persistence.
///
/// Private fields prevent callers from forging the target binding or expected
/// job identity on `finish_delivery`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryTicket {
    loop_id: String,
    attempt_id: u64,
    expected_job: JobIdentity,
    source: AttemptSource,
}

impl DeliveryTicket {
    pub fn loop_id(&self) -> &str {
        &self.loop_id
    }

    pub fn attempt_id(&self) -> u64 {
        self.attempt_id
    }

    pub fn expected_job(&self) -> JobIdentity {
        self.expected_job
    }

    pub fn source(&self) -> AttemptSource {
        self.source
    }
}

/// Verified caller identity derived from peer/session context on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerContext {
    pub channel: String,
    pub profile: String,
    pub verified: bool,
}

/// Trigger source recorded on every delivery attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptSource {
    Scheduled,
    Catchup,
    Manual,
    Restart,
}

/// Outcome recorded on every delivery attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    InFlight,
    Delivered,
    Blocked,
    Stopped,
    UnknownAfterCrash,
}

/// Persistent delivery attempt record (never stores prompt body text).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryAttempt {
    pub attempt_id: u64,
    pub at_ms: u64,
    pub source: AttemptSource,
    pub outcome: AttemptOutcome,
    pub reason: String,
}

/// Specification passed when creating a same-conversation loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewLoopSpec {
    pub binding: LoopBinding,
    pub label: String,
    pub prompt: String,
    pub interval_ms: u64,
}

/// Partial update allowed for an existing loop (never alters binding or holds).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopEdit {
    pub label: Option<String>,
    pub prompt: Option<String>,
    pub interval_ms: Option<u64>,
}

/// Persisted state of one same-conversation loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopRecord {
    pub id: String,
    pub binding: LoopBinding,
    pub label: String,
    pub prompt: String,
    pub interval_ms: u64,
    pub next_due_ms: u64,
    pub orig_due_ms: Option<u64>,
    pub missed_count: u64,
    pub waiting_reason: Option<String>,
    pub paused_individual: bool,
    pub paused_by_global: bool,
    pub pending_review: bool,
    pub attempts: Vec<DeliveryAttempt>,
}

/// Foreground agent status observed on a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Done,
    Idle,
    Working,
    Blocked,
    Error,
}

/// Input-box condition observed on a tab (whitespace-only counts as Draft).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoxState {
    Empty,
    Draft(String),
    HalfLine,
    Menu,
    ShellMode,
    Unknown,
}

/// Source-tab question panel state (`ask.user`), including routed/folded states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionState {
    None,
    OpenHere,
    RoutedToConsole,
    Folded,
    Unverifiable,
}

/// Snapshot of a tab evaluated by the unified safety gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabObservation {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub numeric_session_id: u64,
    pub conversation_id: Option<String>,
    pub live_job: Option<JobIdentity>,
    pub tab_started: bool,
    pub trusted_foreground_agent: bool,
    pub status: Option<AgentStatus>,
    /// True when any OSC 7501 record (including sub-tasks) is Working/Blocked,
    /// so a stale Done can never mask active work or a prompt.
    pub any_working_or_blocked: bool,
    /// True when `Idle` came from dismissing/acknowledging a `Done`/`Error` notice.
    pub status_from_ack: bool,
    pub bracketed_paste: bool,
    pub box_state: BoxState,
    pub question: QuestionState,
    /// Previous loop turn has been confirmed received and completed.
    pub previous_turn_completed: bool,
    /// Last human key age in milliseconds (must NOT trigger Ember 10m hold).
    pub last_human_key_age_ms: Option<u64>,
    pub daemon_supports_gate: bool,
}

/// Second-phase observation right after bracketed paste and before Enter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreEnterObservation {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub conversation_id: Option<String>,
    pub live_job: Option<JobIdentity>,
    pub pasted_text_matches_verbatim: bool,
    pub new_prompt_or_menu_or_shell: bool,
}

/// Decision returned by the unified safety gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateDecision {
    Allow { live_job: JobIdentity },
    Wait { reason: String },
    Stop { reason: String },
}

/// Human resolution for an `unknown_after_crash` attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownResolution {
    MarkSent,
    MarkNotSent,
}

/// Outcome of a single delivery attempt (including buffered human keys).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryOutcome {
    pub attempt: DeliveryAttempt,
    pub sent_enter: bool,
    pub cleared_input: bool,
    pub returned_human_keys: Vec<u8>,
}

/// Errors returned by the loop model, scheduler, and store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopError {
    Unimplemented(&'static str),
    InvalidInterval,
    TooManyLoopsOnTab,
    PromptTooLarge,
    UnsafeControlChar,
    UnauthorizedCaller,
    NotFound(String),
    Paused,
    PendingReview,
    BindingChanged,
    InvalidTicket,
    DuplicateAttempt,
    StoreFailed(String),
}

/// Result of loading persisted loop state from disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadResult {
    pub records: Vec<LoopRecord>,
    pub corrupt_backup: Option<std::path::PathBuf>,
    pub warning: Option<String>,
}

/// Parse an interval string (`1m`, `10m`, `2h`, `1d`) into milliseconds.
pub fn parse_interval_ms(_raw: &str) -> Result<u64, LoopError> {
    Err(LoopError::Unimplemented("parse_interval_ms"))
}

/// Format a loop attempt or diagnostic line without leaking the prompt body.
pub fn format_safe_log_line(_record: &LoopRecord, _attempt: &DeliveryAttempt) -> String {
    String::new()
}

/// Pure in-memory scheduler & state machine driven by an injected fake clock.
#[derive(Clone, Debug, Default)]
pub struct LoopEngine {
    _private: (),
}

impl LoopEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(
        &mut self,
        _caller: &CallerContext,
        _spec: NewLoopSpec,
        _now_ms: u64,
    ) -> Result<LoopRecord, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::add"))
    }

    pub fn get(&self, _loop_id: &str) -> Option<&LoopRecord> {
        None
    }

    pub fn list(&self) -> &[LoopRecord] {
        &[]
    }

    pub fn evaluate_gate(
        &self,
        _loop_id: &str,
        _obs: &TabObservation,
    ) -> Result<GateDecision, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::evaluate_gate"))
    }

    pub fn on_tick(
        &mut self,
        _now_ms: u64,
        _obs: &TabObservation,
    ) -> Result<Vec<(String, GateDecision)>, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::on_tick"))
    }

    pub fn next_wake_ms(&self, _now_ms: u64) -> Option<u64> {
        None
    }

    pub fn pause(&mut self, _loop_id: &str) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::pause"))
    }

    pub fn resume(&mut self, _loop_id: &str, _now_ms: u64) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::resume"))
    }

    pub fn pause_all(&mut self) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::pause_all"))
    }

    pub fn resume_all(&mut self, _now_ms: u64) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::resume_all"))
    }

    pub fn edit(
        &mut self,
        _caller: &CallerContext,
        _loop_id: &str,
        _edit: LoopEdit,
        _now_ms: u64,
    ) -> Result<LoopRecord, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::edit"))
    }

    pub fn remove(&mut self, _loop_id: &str) -> Result<LoopRecord, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::remove"))
    }

    pub fn restore(&mut self, _record: LoopRecord, _now_ms: u64) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::restore"))
    }

    pub fn run_now(
        &mut self,
        _caller: &CallerContext,
        _loop_id: &str,
        _obs: &TabObservation,
        _now_ms: u64,
    ) -> Result<GateDecision, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::run_now"))
    }

    /// Run full safety gate, persist a unique `InFlight` attempt via `store`,
    /// and only then mint a single-use [`DeliveryTicket`].
    pub fn begin_delivery(
        &mut self,
        _loop_id: &str,
        _source: AttemptSource,
        _obs: &TabObservation,
        _now_ms: u64,
        _store: &dyn LoopStore,
    ) -> Result<DeliveryTicket, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::begin_delivery"))
    }

    /// Complete a delivery using the exact single-use [`DeliveryTicket`] minted
    /// by [`Self::begin_delivery`]. Callers cannot supply target or expected
    /// job fields.
    pub fn finish_delivery(
        &mut self,
        _ticket: DeliveryTicket,
        _pre_enter: &PreEnterObservation,
        _paste_ok: bool,
        _buffered_human_keys: Vec<u8>,
        _now_ms: u64,
        _store: &dyn LoopStore,
    ) -> Result<DeliveryOutcome, LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::finish_delivery"))
    }

    pub fn resolve_unknown(
        &mut self,
        _loop_id: &str,
        _resolution: UnknownResolution,
        _now_ms: u64,
    ) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::resolve_unknown"))
    }

    pub fn on_tab_closed(&mut self, _tab_id: &str) -> Vec<LoopRecord> {
        Vec::new()
    }

    pub fn on_tab_reopened(&mut self, _saved: Vec<LoopRecord>) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("LoopEngine::on_tab_reopened"))
    }

    pub fn recover_after_restart(&mut self, _records: Vec<LoopRecord>) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented(
            "LoopEngine::recover_after_restart",
        ))
    }
}

/// Persistence boundary for atomic `0600` storage and fault injection in tests.
pub trait LoopStore {
    fn save(&self, records: &[LoopRecord]) -> Result<(), LoopError>;
    fn load(&self) -> Result<LoadResult, LoopError>;
}

/// Atomic user-only (`0600`) JSON file store stub.
#[derive(Clone, Debug)]
pub struct FileLoopStore {
    pub path: std::path::PathBuf,
}

impl FileLoopStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }
}

impl LoopStore for FileLoopStore {
    fn save(&self, _records: &[LoopRecord]) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented("FileLoopStore::save"))
    }

    fn load(&self) -> Result<LoadResult, LoopError> {
        Err(LoopError::Unimplemented("FileLoopStore::load"))
    }
}
