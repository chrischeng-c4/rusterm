//! Close-eligibility evaluator, selection state, and two-phase close gate (#503).

use super::git_verify::{verify_code_delivery, verify_non_code_artifact, PrVerifier};
use super::model::{
    bindings_match_lifecycle, canonical_work_root, strict_ids_equal, validate_id,
    work_kind_matches_revision, work_roots_match, AgentKind, CheckedRevision,
    CloseEligibilityToken, LiveAgentInstance, LiveTargetGuard, LiveTargetResolver, LiveTargetState,
    ReceiptError, ReportKind, ResumeSupport, RetentionReason, ReviewVerdict, TaskState,
    UNDO_POOL_LIMIT,
};
use super::service::TaskReceiptService;
use super::store::ReceiptStore;
use std::collections::BTreeMap;
use std::path::PathBuf;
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
    pub work_root: PathBuf,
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
    pub active_task_generation: u64,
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
    pub token: CloseEligibilityToken,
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

/// Manages user selection bound to exact `CloseEligibilityToken` (defaults to zero checked).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionState {
    selected: BTreeMap<String, CloseEligibilityToken>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecomputeReport {
    pub kept: Vec<String>,
    pub dropped: Vec<(String, Vec<RetentionReason>)>,
}

impl SelectionState {
    pub fn empty() -> Self {
        Self {
            selected: BTreeMap::new(),
        }
    }

    pub fn toggle(&mut self, tab_id: &str, eligible: &CloseListSnapshot) {
        if self.selected.contains_key(tab_id) {
            self.selected.remove(tab_id);
        } else if let Some(tab) = eligible.eligible.iter().find(|t| t.tab_id == tab_id) {
            self.selected.insert(tab_id.to_owned(), tab.token.clone());
        }
    }

    pub fn select_all_eligible(&mut self, eligible: &CloseListSnapshot) {
        self.selected.clear();
        for tab in &eligible.eligible {
            self.selected.insert(tab.tab_id.clone(), tab.token.clone());
        }
    }

    pub fn clear(&mut self) {
        self.selected.clear();
    }

    pub fn selected_ids(&self) -> Vec<String> {
        self.selected.keys().cloned().collect()
    }

    /// Preserves selections ONLY when the full `CloseEligibilityToken` is identical
    /// (so a new assignment or switch to another accepted task drops the selection
    /// even when no new keystrokes occurred).
    pub fn recompute_on_return(&mut self, fresh: &CloseListSnapshot) -> RecomputeReport {
        let eligible_map: BTreeMap<&str, &CloseEligibilityToken> = fresh
            .eligible
            .iter()
            .map(|t| (t.tab_id.as_str(), &t.token))
            .collect();
        let retained_map: BTreeMap<&str, &[RetentionReason]> = fresh
            .retained
            .iter()
            .map(|r| (r.tab_id.as_str(), r.reasons.as_slice()))
            .collect();

        let mut kept = Vec::new();
        let mut dropped = Vec::new();
        let prior: Vec<(String, CloseEligibilityToken)> = self
            .selected
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.selected.clear();

        for (id, prior_token) in prior {
            match eligible_map.get(id.as_str()) {
                Some(&fresh_token) if *fresh_token == prior_token => {
                    self.selected.insert(id.clone(), fresh_token.clone());
                    kept.push(id);
                }
                Some(_) => {
                    dropped.push((id, vec![RetentionReason::SelectionStale]));
                }
                None => {
                    let reasons = retained_map
                        .get(id.as_str())
                        .map(|s| (*s).to_vec())
                        .unwrap_or_else(|| vec![RetentionReason::StaleInstance]);
                    dropped.push((id, reasons));
                }
            }
        }
        RecomputeReport { kept, dropped }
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
    SoftClosed {
        tab_id: String,
    },
    Skipped {
        tab_id: String,
        reasons: Vec<RetentionReason>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseExecutionReport {
    pub closed: Vec<String>,
    pub skipped: Vec<(String, Vec<RetentionReason>)>,
}

/// Serialized terminal-owner final commit gate (Phase B).
/// Implementations check live state, full binding token, `input_seq`, and undo pool capacity
/// and execute soft-close in ONE operation without yielding to external IO.
pub trait TerminalOwnerGate {
    /// Invoked right before entering the serialized store+close critical section.
    fn before_phase_b(&self, _tab_id: &str) {}

    fn check_and_soft_close(
        &self,
        expected: &EligibleTab,
        store_check: Result<(), RetentionReason>,
    ) -> CloseGateResult;
}

/// Isolated test double representing the terminal owner and 20-slot undo pool.
/// Never touches any real tab or process.
pub struct FakeTerminalOwner {
    inner: Mutex<FakeOwnerInner>,
}

type BeforeCommitHook = Box<dyn Fn(&str) + Send + Sync>;

struct FakeOwnerInner {
    tabs: BTreeMap<String, LiveTabSnapshot>,
    undo_pool: Vec<UndoPoolEntry>,
    closed_tabs: Vec<String>,
    before_commit_hook: Option<BeforeCommitHook>,
    inside_close_hook: Option<BeforeCommitHook>,
}

impl FakeTerminalOwner {
    pub fn new(tabs: Vec<LiveTabSnapshot>, undo_pool: Vec<UndoPoolEntry>) -> Self {
        let map = tabs.into_iter().map(|t| (t.tab_id.clone(), t)).collect();
        Self {
            inner: Mutex::new(FakeOwnerInner {
                tabs: map,
                undo_pool,
                closed_tabs: Vec::new(),
                before_commit_hook: None,
                inside_close_hook: None,
            }),
        }
    }

    pub fn set_before_commit_hook(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        let mut guard = self.inner.lock().expect("fake owner lock");
        guard.before_commit_hook = Some(Box::new(hook));
    }

    pub fn set_inside_close_hook(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        let mut guard = self.inner.lock().expect("fake owner lock");
        guard.inside_close_hook = Some(Box::new(hook));
    }

    pub fn mutate_tab(&self, tab_id: &str, f: impl FnOnce(&mut LiveTabSnapshot)) {
        let mut guard = self.inner.lock().expect("fake owner lock");
        if let Some(tab) = guard.tabs.get_mut(tab_id) {
            f(tab);
        }
    }

    pub fn closed_tabs(&self) -> Vec<String> {
        self.inner
            .lock()
            .expect("fake owner lock")
            .closed_tabs
            .clone()
    }

    pub fn undo_pool(&self) -> Vec<UndoPoolEntry> {
        self.inner
            .lock()
            .expect("fake owner lock")
            .undo_pool
            .clone()
    }

    pub fn pool_limit(&self) -> usize {
        UNDO_POOL_LIMIT
    }
}

fn push_unique(reasons: &mut Vec<RetentionReason>, reason: RetentionReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn check_live_safety(tab: &LiveTabSnapshot, reasons: &mut Vec<RetentionReason>) {
    if tab.is_console {
        push_unique(reasons, RetentionReason::IsConsole);
    }
    if tab.pinned {
        push_unique(reasons, RetentionReason::IsPinned);
    }
    if tab.is_shell {
        push_unique(reasons, RetentionReason::IsShell);
    }
    if tab.is_private_tty {
        push_unique(reasons, RetentionReason::IsPrivateTty);
    }
    if tab.lazy_or_resuming_217 {
        push_unique(reasons, RetentionReason::LazyOrResumingTab);
    }
    if !tab.daemon_reachable {
        push_unique(reasons, RetentionReason::DaemonUnreachable);
    }
    if !matches!(tab.agent_state, AgentLiveState::Idle | AgentLiveState::Done)
        || tab.subtasks > 0
        || tab.has_stopped_job
    {
        push_unique(reasons, RetentionReason::AgentActive);
    }
    if tab.asking_user {
        push_unique(reasons, RetentionReason::PendingAskUser);
    }
    if tab.has_pending_loop_or_cron {
        push_unique(reasons, RetentionReason::PendingLoopOrCron);
    }
    if tab.has_background_or_detached_process {
        push_unique(reasons, RetentionReason::BackgroundProcessActive);
    }
    if tab.has_held_text {
        push_unique(reasons, RetentionReason::HeldTextPending);
    }
    match tab.input_box {
        InputBoxState::EmptyReadable => {}
        InputBoxState::HasDraft
        | InputBoxState::HasStashedDraft
        | InputBoxState::ShellMode
        | InputBoxState::MenuOpen => push_unique(reasons, RetentionReason::UnsentDraftOrInput),
        InputBoxState::Unreadable => push_unique(reasons, RetentionReason::InputBoxUnreadable),
    }
}

fn check_instance_matches(
    tab: &LiveTabSnapshot,
    expected_epoch: u64,
    expected_instance: &LiveAgentInstance,
    expected_input_seq: u64,
    reasons: &mut Vec<RetentionReason>,
) {
    if tab.tab_reopen_epoch != expected_epoch {
        push_unique(reasons, RetentionReason::TabReopened);
    }
    let Some(live) = tab.live_instance.as_ref() else {
        push_unique(reasons, RetentionReason::UnknownIdentity);
        return;
    };
    if live.shell_pid == 0
        || live.shell_started_us == 0
        || live.agent_pid == 0
        || live.agent_started_us == 0
        || live.conversation_id.is_none()
        || expected_instance.conversation_id.is_none()
    {
        push_unique(reasons, RetentionReason::UnknownIdentity);
        return;
    }
    if !strict_ids_equal(
        live.conversation_id.as_deref(),
        expected_instance.conversation_id.as_deref(),
    ) {
        push_unique(reasons, RetentionReason::ConversationReplaced);
    }
    if live.shell_pid != expected_instance.shell_pid
        || live.shell_started_us != expected_instance.shell_started_us
        || live.agent_pid != expected_instance.agent_pid
        || live.agent_started_us != expected_instance.agent_started_us
        || live.agent_kind != expected_instance.agent_kind
    {
        push_unique(reasons, RetentionReason::StaleInstance);
    }
    if tab.input_seq != expected_input_seq {
        push_unique(reasons, RetentionReason::InputSeqChanged);
    }
}

struct FakeTerminalOwnerGuard<'a>(std::sync::MutexGuard<'a, FakeOwnerInner>);

impl LiveTargetGuard for FakeTerminalOwnerGuard<'_> {
    fn lookup_live_target(
        &self,
        profile_id: &str,
        workspace_key: &str,
        tab_id: &str,
    ) -> Option<LiveTargetState> {
        let tab = self.0.tabs.get(tab_id)?;
        if !strict_ids_equal(Some(&tab.profile_id), Some(profile_id))
            || !strict_ids_equal(Some(&tab.workspace_key), Some(workspace_key))
        {
            return None;
        }
        Some(LiveTargetState {
            profile_id: tab.profile_id.clone(),
            workspace_key: tab.workspace_key.clone(),
            tab_id: tab.tab_id.clone(),
            work_root: tab.work_root.clone(),
            daemon_reachable: tab.daemon_reachable,
            workspace_console_tab_id: tab.workspace_console_tab_id.clone(),
            tab_reopen_epoch: tab.tab_reopen_epoch,
            active_task_generation: tab.active_task_generation,
            input_seq: tab.input_seq,
            live_instance: tab.live_instance.clone(),
        })
    }
}

impl LiveTargetResolver for FakeTerminalOwner {
    fn lookup_live_target(
        &self,
        profile_id: &str,
        workspace_key: &str,
        tab_id: &str,
    ) -> Option<LiveTargetState> {
        let guard = self.inner.lock().ok()?;
        FakeTerminalOwnerGuard(guard).lookup_live_target(profile_id, workspace_key, tab_id)
    }

    fn lock_live_target(&self) -> Result<Box<dyn LiveTargetGuard + '_>, ReceiptError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| ReceiptError::UnknownIdentity)?;
        Ok(Box::new(FakeTerminalOwnerGuard(guard)))
    }
}

impl TerminalOwnerGate for FakeTerminalOwner {
    fn before_phase_b(&self, tab_id: &str) {
        let hook = self
            .inner
            .lock()
            .expect("fake owner lock")
            .before_commit_hook
            .take();
        if let Some(h) = hook {
            h(tab_id);
        }
    }

    fn check_and_soft_close(
        &self,
        expected: &EligibleTab,
        store_check: Result<(), RetentionReason>,
    ) -> CloseGateResult {
        let mut guard = self.inner.lock().expect("fake owner lock");
        let Some(live_tab) = guard.tabs.get(&expected.tab_id) else {
            return CloseGateResult::Skipped {
                tab_id: expected.tab_id.clone(),
                reasons: vec![RetentionReason::UnknownIdentity],
            };
        };

        let mut reasons = Vec::new();
        let tok = &expected.token;

        // Verify full context binding in the same serialized terminal-owner operation.
        if !strict_ids_equal(Some(&live_tab.profile_id), Some(&tok.profile_id))
            || !strict_ids_equal(Some(&live_tab.workspace_key), Some(&tok.workspace_key))
            || !strict_ids_equal(Some(&live_tab.tab_id), Some(&tok.tab_id))
        {
            push_unique(&mut reasons, RetentionReason::StaleInstance);
        }
        if !strict_ids_equal(
            live_tab.workspace_console_tab_id.as_deref(),
            Some(&tok.console_tab_id),
        ) {
            push_unique(&mut reasons, RetentionReason::ConsoleChanged);
        }
        if !work_roots_match(&live_tab.work_root, &tok.server_work_root) {
            push_unique(&mut reasons, RetentionReason::UntrustedWorkRoot);
        }
        if live_tab.active_task_generation == 0 {
            push_unique(&mut reasons, RetentionReason::UnknownIdentity);
        } else if live_tab.active_task_generation != tok.task_generation {
            push_unique(&mut reasons, RetentionReason::SelectionStale);
        }

        check_live_safety(live_tab, &mut reasons);
        check_instance_matches(
            live_tab,
            tok.tab_reopen_epoch,
            &tok.instance,
            tok.input_seq,
            &mut reasons,
        );

        // Merge serialized store receipt digest & full-task-set check result.
        if let Err(reason) = store_check {
            push_unique(&mut reasons, reason);
        }

        // Hard 20-slot soft-close live-terminal protection: never evict a live parked PTY.
        if guard.undo_pool.len() >= UNDO_POOL_LIMIT {
            let can_evict_cold = guard
                .undo_pool
                .first()
                .is_some_and(|oldest| !oldest.has_live_terminal);
            if !can_evict_cold {
                push_unique(&mut reasons, RetentionReason::UndoPoolLiveFull);
            }
        }

        if !reasons.is_empty() {
            return CloseGateResult::Skipped {
                tab_id: expected.tab_id.clone(),
                reasons,
            };
        }

        // Optional deterministic test hook invoked inside the commit critical section.
        if let Some(h) = guard.inside_close_hook.take() {
            h(&expected.tab_id);
        }

        if guard.undo_pool.len() >= UNDO_POOL_LIMIT {
            guard.undo_pool.remove(0);
        }
        guard.undo_pool.push(UndoPoolEntry {
            tab_id: expected.tab_id.clone(),
            has_live_terminal: true,
        });
        guard.tabs.remove(&expected.tab_id);
        guard.closed_tabs.push(expected.tab_id.clone());
        CloseGateResult::SoftClosed {
            tab_id: expected.tab_id.clone(),
        }
    }
}

/// Phase A (non-atomic) evaluation of all candidate tabs from ONE consistent snapshot.
/// Any store outage, corruption, or inconsistency stops and retains the ENTIRE batch.
pub fn evaluate_candidates<S: ReceiptStore>(
    service: &TaskReceiptService<S>,
    pr_verifier: &dyn PrVerifier,
    tabs: &[LiveTabSnapshot],
) -> CloseListSnapshot {
    let snapshot = match service.store().read_consistent_snapshot() {
        Ok(snap) => snap,
        Err(err) => {
            let retained = tabs
                .iter()
                .map(|t| RetainedTab {
                    tab_id: t.tab_id.clone(),
                    tab_name: t.tab_name.clone(),
                    agent_kind: t.agent_kind,
                    reasons: vec![RetentionReason::StoreError],
                })
                .collect();
            return CloseListSnapshot {
                eligible: Vec::new(),
                retained,
                store_error: Some(err),
            };
        }
    };

    let mut eligible = Vec::new();
    let mut retained = Vec::new();

    for tab in tabs {
        let mut reasons = Vec::new();
        check_live_safety(tab, &mut reasons);

        if validate_id(&tab.profile_id).is_err()
            || validate_id(&tab.workspace_key).is_err()
            || validate_id(&tab.tab_id).is_err()
            || tab.active_task_generation == 0
        {
            push_unique(&mut reasons, RetentionReason::UnknownIdentity);
        }
        let canon_tab_root = match canonical_work_root(&tab.work_root) {
            Ok(root) => Some(root),
            Err(_) => {
                push_unique(&mut reasons, RetentionReason::UntrustedWorkRoot);
                None
            }
        };

        let all_tasks = snapshot.tasks_for_tab(&tab.profile_id, &tab.tab_id);
        let Some(latest) = snapshot.latest_task_for_tab(&tab.profile_id, &tab.tab_id) else {
            push_unique(&mut reasons, RetentionReason::NoReceipt);
            retained.push(RetainedTab {
                tab_id: tab.tab_id.clone(),
                tab_name: tab.tab_name.clone(),
                agent_kind: tab.agent_kind,
                reasons,
            });
            continue;
        };

        if tab.active_task_generation > 0
            && tab.active_task_generation != latest.binding.task_generation
        {
            push_unique(&mut reasons, RetentionReason::NotLatestAssignment);
        }

        // Multi-task safety: EVERY task on this tab must be Accepted and verified.
        if all_tasks.iter().any(|t| t.state != TaskState::Accepted) {
            push_unique(&mut reasons, RetentionReason::MultiTaskOpen);
        }

        // Verify ALL tasks on the tab; capture the latest task's binding details for the token.
        let mut latest_details: Option<(String, String, String)> = None;
        for task in &all_tasks {
            if !strict_ids_equal(Some(&tab.profile_id), Some(&task.profile_id))
                || !strict_ids_equal(Some(&tab.workspace_key), Some(&task.workspace_key))
            {
                push_unique(&mut reasons, RetentionReason::StaleInstance);
            }
            if task.binding.task_generation == 0
                || (tab.active_task_generation > 0
                    && task.binding.task_generation > tab.active_task_generation)
            {
                push_unique(&mut reasons, RetentionReason::NotLatestAssignment);
            }
            if !strict_ids_equal(
                tab.workspace_console_tab_id.as_deref(),
                Some(&task.intended_console_tab_id),
            ) {
                push_unique(&mut reasons, RetentionReason::ConsoleChanged);
            }
            if !work_roots_match(&tab.work_root, &task.server_work_root) {
                push_unique(&mut reasons, RetentionReason::UntrustedWorkRoot);
            }

            match task.state {
                TaskState::Accepted => {}
                TaskState::Assigned => push_unique(&mut reasons, RetentionReason::NoReceipt),
                TaskState::Submitted => push_unique(&mut reasons, RetentionReason::PendingReview),
                TaskState::Returned => push_unique(&mut reasons, RetentionReason::ReturnedDelivery),
                TaskState::Blocked => push_unique(&mut reasons, RetentionReason::BlockedReport),
                TaskState::Invalidated => push_unique(&mut reasons, RetentionReason::StaleInstance),
            }

            let Some(delivery_id) = task.latest_delivery_id.as_deref() else {
                push_unique(&mut reasons, RetentionReason::NoReceipt);
                continue;
            };
            let Some(delivery) = snapshot.get_delivery(&tab.profile_id, delivery_id) else {
                push_unique(&mut reasons, RetentionReason::NoReceipt);
                continue;
            };
            if delivery.report_kind != ReportKind::Delivery {
                push_unique(&mut reasons, RetentionReason::BlockedReport);
            }
            if delivery.returned_terminal {
                push_unique(&mut reasons, RetentionReason::ReturnedDelivery);
            }
            if delivery.worker_tab_id != task.worker_tab_id
                || delivery.author_agent != delivery.binding.instance.agent_kind
                || !bindings_match_lifecycle(&delivery.binding, &task.binding)
            {
                push_unique(&mut reasons, RetentionReason::UnknownIdentity);
            }

            let Some(decision_id) = task.latest_decision_id.as_deref() else {
                push_unique(&mut reasons, RetentionReason::PendingReview);
                continue;
            };
            match snapshot.get_decision(&tab.profile_id, decision_id) {
                Some(dec) => {
                    if dec.verdict != ReviewVerdict::Accept
                        || dec.task_id != task.task_id
                        || dec.assignment_id != task.assignment_id
                        || dec.delivery_id != delivery.delivery_id
                        || dec.reviewed_revision_key != delivery.checked_revision.key()
                        || !strict_ids_equal(
                            Some(&dec.reviewer_tab_id),
                            Some(&task.intended_console_tab_id),
                        )
                    {
                        push_unique(&mut reasons, RetentionReason::StaleInstance);
                    }
                }
                None => push_unique(&mut reasons, RetentionReason::PendingReview),
            }

            check_instance_matches(
                tab,
                delivery.binding.tab_reopen_epoch,
                &delivery.binding.instance,
                delivery.binding.input_seq,
                &mut reasons,
            );

            // Revision root must strictly match trusted tab work root (no empty bypass).
            let rev_root = match &delivery.checked_revision {
                CheckedRevision::Code { repo_root, .. } => repo_root,
                CheckedRevision::Artifact { workspace_root, .. } => workspace_root,
            };
            if !work_roots_match(&tab.work_root, rev_root) {
                push_unique(&mut reasons, RetentionReason::UntrustedWorkRoot);
            }

            if !work_kind_matches_revision(task.work_kind, &delivery.checked_revision) {
                push_unique(&mut reasons, RetentionReason::StoreError);
            }

            let verify_reasons = match &delivery.checked_revision {
                CheckedRevision::Code {
                    repo_root,
                    branch,
                    commit_sha,
                } => verify_code_delivery(
                    repo_root,
                    branch,
                    commit_sha,
                    delivery.pr_hint.as_ref(),
                    pr_verifier,
                ),
                CheckedRevision::Artifact {
                    workspace_root,
                    relative_path,
                    sha256,
                } => verify_non_code_artifact(workspace_root, relative_path, sha256),
            };
            for r in verify_reasons {
                push_unique(&mut reasons, r);
            }

            if task.task_id == latest.task_id {
                latest_details = Some((
                    delivery.delivery_id.clone(),
                    decision_id.to_owned(),
                    delivery.checked_revision.key(),
                ));
            }
        }

        if reasons.is_empty() {
            let digest = match snapshot.tab_receipt_digest(&tab.profile_id, &tab.tab_id) {
                Ok(d) => Some(d),
                Err(_) => {
                    push_unique(&mut reasons, RetentionReason::StoreError);
                    None
                }
            };
            if let (
                Some((delivery_id, decision_id, rev_key)),
                Some(live_instance),
                Some(server_work_root),
                Some(tab_receipt_digest),
            ) = (
                latest_details,
                tab.live_instance.clone(),
                canon_tab_root,
                digest,
            ) {
                let token = CloseEligibilityToken {
                    profile_id: tab.profile_id.clone(),
                    workspace_key: tab.workspace_key.clone(),
                    tab_id: tab.tab_id.clone(),
                    console_tab_id: latest.intended_console_tab_id.clone(),
                    server_work_root,
                    tab_reopen_epoch: latest.binding.tab_reopen_epoch,
                    task_generation: latest.binding.task_generation,
                    instance: live_instance.clone(),
                    task_id: latest.task_id.clone(),
                    assignment_id: latest.assignment_id.clone(),
                    delivery_id: delivery_id.clone(),
                    decision_id,
                    reviewed_revision_key: rev_key,
                    tab_receipt_digest,
                    input_seq: tab.input_seq,
                };
                eligible.push(EligibleTab {
                    tab_id: tab.tab_id.clone(),
                    tab_name: tab.tab_name.clone(),
                    agent_kind: tab.agent_kind,
                    resume_support: tab.agent_kind.resume_support(),
                    task_id: latest.task_id.clone(),
                    assignment_id: latest.assignment_id.clone(),
                    delivery_id,
                    expected_input_seq: tab.input_seq,
                    expected_epoch: latest.binding.tab_reopen_epoch,
                    expected_instance: live_instance,
                    token,
                    summary: latest.summary.clone(),
                });
            } else {
                if reasons.is_empty() {
                    push_unique(&mut reasons, RetentionReason::UnknownIdentity);
                }
                retained.push(RetainedTab {
                    tab_id: tab.tab_id.clone(),
                    tab_name: tab.tab_name.clone(),
                    agent_kind: tab.agent_kind,
                    reasons,
                });
            }
        } else {
            retained.push(RetainedTab {
                tab_id: tab.tab_id.clone(),
                tab_name: tab.tab_name.clone(),
                agent_kind: tab.agent_kind,
                reasons,
            });
        }
    }

    CloseListSnapshot {
        eligible,
        retained,
        store_error: None,
    }
}

/// Two-phase human-initiated soft-close execution (no force close, no auto close).
pub fn execute_close_plan<S: ReceiptStore>(
    service: &TaskReceiptService<S>,
    pr_verifier: &dyn PrVerifier,
    tabs: &[LiveTabSnapshot],
    selection: &SelectionState,
    gate: &dyn TerminalOwnerGate,
) -> CloseExecutionReport {
    if selection.selected.is_empty() {
        return CloseExecutionReport {
            closed: Vec::new(),
            skipped: Vec::new(),
        };
    }

    // Phase A: non-atomic external re-evaluation of the selected subset.
    let fresh = evaluate_candidates(service, pr_verifier, tabs);
    if fresh.store_error.is_some() {
        let skipped = selection
            .selected
            .keys()
            .map(|id| (id.clone(), vec![RetentionReason::StoreError]))
            .collect();
        return CloseExecutionReport {
            closed: Vec::new(),
            skipped,
        };
    }
    let eligible_map: BTreeMap<&str, &EligibleTab> = fresh
        .eligible
        .iter()
        .map(|e| (e.tab_id.as_str(), e))
        .collect();
    let retained_map: BTreeMap<&str, &[RetentionReason]> = fresh
        .retained
        .iter()
        .map(|r| (r.tab_id.as_str(), r.reasons.as_slice()))
        .collect();

    let mut closed = Vec::new();
    let mut skipped = Vec::new();

    for (id, selected_token) in &selection.selected {
        let Some(candidate) = eligible_map.get(id.as_str()) else {
            let reasons = retained_map
                .get(id.as_str())
                .map(|s| (*s).to_vec())
                .unwrap_or_else(|| vec![RetentionReason::UnknownIdentity]);
            skipped.push((id.clone(), reasons));
            continue;
        };

        // Ensure the fresh candidate still matches the EXACT token the user selected.
        if &candidate.token != selected_token {
            skipped.push((id.clone(), vec![RetentionReason::SelectionStale]));
            continue;
        }

        // Phase B: verify store state and commit soft-close inside ONE serialized critical section.
        gate.before_phase_b(id);
        let gate_result = service.store().with_serialized_read(|live_snap| {
            let tok = &candidate.token;
            let store_check = match live_snap.tab_receipt_digest(&tok.profile_id, &tok.tab_id) {
                Ok(live_digest) if live_digest == tok.tab_receipt_digest => {
                    let live_tasks = live_snap.tasks_for_tab(&tok.profile_id, &tok.tab_id);
                    if live_tasks.iter().any(|t| t.state != TaskState::Accepted) {
                        Err(RetentionReason::MultiTaskOpen)
                    } else {
                        Ok(())
                    }
                }
                Ok(_) => Err(RetentionReason::SelectionStale),
                Err(_) => Err(RetentionReason::StoreError),
            };
            Ok(gate.check_and_soft_close(candidate, store_check))
        });

        match gate_result {
            Ok(CloseGateResult::SoftClosed { tab_id }) => closed.push(tab_id),
            Ok(CloseGateResult::Skipped { tab_id, reasons }) => skipped.push((tab_id, reasons)),
            Err(_) => skipped.push((id.clone(), vec![RetentionReason::StoreError])),
        }
    }

    CloseExecutionReport { closed, skipped }
}
