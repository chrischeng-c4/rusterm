//! Close-eligibility evaluator, selection state, and two-phase close gate (#503).

use super::git_verify::PrVerifier;
use super::model::{
    AgentKind, LiveAgentInstance, ReceiptError, ResumeSupport, RetentionReason, UNDO_POOL_LIMIT,
};
use super::service::TaskReceiptService;
use super::store::ReceiptStore;
use std::collections::BTreeSet;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentLiveState {
    Idle,
    Done,
    Working,
    BlockedPermission,
    BlockedQuestion,
    BlockedAuth,
    Error,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBoxState {
    EmptyReadable,
    HasDraft,
    HasStashedDraft,
    ShellMode,
    MenuOpen,
    Unreadable,
}

/// Non-LLM live snapshot of one tab for eligibility evaluation.
/// Never carries terminal text, draft content, or question/answer strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTabSnapshot {
    pub profile_id: String,
    pub workspace_key: String,
    pub workspace_console_tab_id: Option<String>,
    pub tab_id: String,
    pub numeric_session_id: Option<u64>,
    pub tab_name: String,
    pub is_console: bool,
    pub pinned: bool,
    pub is_shell: bool,
    pub is_private_tty: bool,
    pub lazy_or_resuming_217: bool,
    pub daemon_reachable: bool,
    pub agent_kind: AgentKind,
    pub agent_state: AgentLiveState,
    pub subtasks: usize,
    pub has_stopped_job: bool,
    pub asking_user: bool,
    pub has_pending_loop_or_cron: bool,
    pub has_background_or_detached_process: bool,
    pub has_held_text: bool,
    pub input_box: InputBoxState,
    pub tab_reopen_epoch: u64,
    pub live_instance: Option<LiveAgentInstance>,
    pub input_seq: u64,
    /// Signals that MUST NEVER make a tab closeable on their own.
    pub mailbox_read_only_signal: bool,
    pub issue_closed_only_signal: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EligibleTab {
    pub tab_id: String,
    pub tab_name: String,
    pub agent_kind: AgentKind,
    pub resume_support: ResumeSupport,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub expected_input_seq: u64,
    pub expected_epoch: u64,
    pub expected_instance: LiveAgentInstance,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedTab {
    pub tab_id: String,
    pub tab_name: String,
    pub agent_kind: AgentKind,
    pub reasons: Vec<RetentionReason>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseListSnapshot {
    pub eligible: Vec<EligibleTab>,
    pub retained: Vec<RetainedTab>,
    pub store_error: Option<ReceiptError>,
}

/// Manages user selection (defaults to zero checked).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionState {
    selected: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecomputeReport {
    pub kept: Vec<String>,
    pub dropped: Vec<(String, Vec<RetentionReason>)>,
}

impl SelectionState {
    pub fn empty() -> Self {
        Self {
            selected: BTreeSet::new(),
        }
    }

    pub fn toggle(&mut self, _tab_id: &str, _eligible: &CloseListSnapshot) {
        unimplemented!("batch 1 TDD stub: SelectionState::toggle")
    }

    pub fn select_all_eligible(&mut self, _eligible: &CloseListSnapshot) {
        unimplemented!("batch 1 TDD stub: SelectionState::select_all_eligible")
    }

    pub fn clear(&mut self) {
        unimplemented!("batch 1 TDD stub: SelectionState::clear")
    }

    pub fn selected_ids(&self) -> Vec<String> {
        self.selected.iter().cloned().collect()
    }

    /// Preserves selections that remain eligible after returning from a tab view,
    /// dropping any invalidated tab with its fresh retention reasons.
    pub fn recompute_on_return(&mut self, _fresh: &CloseListSnapshot) -> RecomputeReport {
        unimplemented!("batch 1 TDD stub: SelectionState::recompute_on_return")
    }
}

/// Represents one entry in the 20-slot recently-closed undo pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoPoolEntry {
    pub tab_id: String,
    /// True when the backing PTY is still alive in the 60s grace window.
    pub has_live_terminal: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseGateResult {
    SoftClosed { tab_id: String },
    Skipped { tab_id: String, reasons: Vec<RetentionReason> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseExecutionReport {
    pub closed: Vec<String>,
    pub skipped: Vec<(String, Vec<RetentionReason>)>,
}

/// Serialized terminal-owner final commit gate (Phase B).
/// Implementations check live state, `input_seq`, and undo pool capacity
/// and execute soft-close in ONE operation without yielding to external IO.
pub trait TerminalOwnerGate {
    fn check_and_soft_close(&self, expected: &EligibleTab) -> CloseGateResult;
}

/// Isolated test double representing the terminal owner and 20-slot undo pool.
/// Never touches any real tab or process.
pub struct FakeTerminalOwner {
    inner: Mutex<FakeOwnerInner>,
}

struct FakeOwnerInner {
    tabs: std::collections::BTreeMap<String, LiveTabSnapshot>,
    undo_pool: Vec<UndoPoolEntry>,
    closed_tabs: Vec<String>,
}

impl FakeTerminalOwner {
    pub fn new(tabs: Vec<LiveTabSnapshot>, undo_pool: Vec<UndoPoolEntry>) -> Self {
        let map = tabs.into_iter().map(|t| (t.tab_id.clone(), t)).collect();
        Self {
            inner: Mutex::new(FakeOwnerInner {
                tabs: map,
                undo_pool,
                closed_tabs: Vec::new(),
            }),
        }
    }

    pub fn mutate_tab(&self, tab_id: &str, f: impl FnOnce(&mut LiveTabSnapshot)) {
        let mut guard = self.inner.lock().expect("fake owner lock");
        if let Some(tab) = guard.tabs.get_mut(tab_id) {
            f(tab);
        }
    }

    pub fn closed_tabs(&self) -> Vec<String> {
        self.inner.lock().expect("fake owner lock").closed_tabs.clone()
    }

    pub fn undo_pool(&self) -> Vec<UndoPoolEntry> {
        self.inner.lock().expect("fake owner lock").undo_pool.clone()
    }

    pub fn pool_limit(&self) -> usize {
        UNDO_POOL_LIMIT
    }
}

impl TerminalOwnerGate for FakeTerminalOwner {
    fn check_and_soft_close(&self, _expected: &EligibleTab) -> CloseGateResult {
        unimplemented!("batch 1 TDD stub: FakeTerminalOwner::check_and_soft_close")
    }
}

/// Phase A (non-atomic) evaluation of all candidate tabs.
pub fn evaluate_candidates<S: ReceiptStore>(
    _service: &TaskReceiptService<S>,
    _pr_verifier: &dyn PrVerifier,
    _tabs: &[LiveTabSnapshot],
) -> CloseListSnapshot {
    unimplemented!("batch 1 TDD stub: evaluate_candidates")
}

/// Two-phase human-initiated soft-close execution (no force close, no auto close).
pub fn execute_close_plan<S: ReceiptStore>(
    _service: &TaskReceiptService<S>,
    _pr_verifier: &dyn PrVerifier,
    _tabs: &[LiveTabSnapshot],
    _selection: &SelectionState,
    _gate: &dyn TerminalOwnerGate,
) -> CloseExecutionReport {
    unimplemented!("batch 1 TDD stub: execute_close_plan")
}
