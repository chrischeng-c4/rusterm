//! Per-tab FIFO message queue for busy/waiting agent tabs (#510, Part 1).
//!
//! Keeps messages queued while an agent reports `Running` or `Waiting` and
//! hands them over one by one via the existing `src/deliver.rs` path. No
//! background timer runs while all queues are empty.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::deliver::{self, For, Message};
use crate::live::SessionId;
use crate::names::CLI;
use crate::sessions::Sessions;
use crate::start_on_show::Told;
use crate::{control, settle_message_status, Program, Rusterm, Status};

/// Maximum waiting messages per tab.
pub(crate) const MAX_QUEUED_PER_TAB: usize = 50;
/// Maximum UTF-8 byte length per message body.
pub(crate) const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// How long to wait for an agent to report `Running`/`Waiting` after handover.
pub(crate) const START_GAP_LIMIT: Duration = Duration::from_secs(30);
/// Backoff when delivery is blocked by a user draft or waiting question.
pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(2);
/// File name inside the channel data dir for window-restart handoff.
pub(crate) const RESTART_FILE: &str = "msg-queue-restart.json";
/// Hard size limit for the restart handoff file (refuse larger files).
pub(crate) const MAX_RESTART_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Reason recorded when an in-flight message survives a window restart/crash.
pub(crate) const UNKNOWN_AFTER_RESTART: &str = "handed over before restart; result is not known";
/// Reason recorded when a delivery outcome is unclear/unknown.
pub(crate) const RESULT_UNKNOWN: &str = "result is not known";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QueuedMsg {
    pub(crate) id: u64,
    pub(crate) profile_id: String,
    pub(crate) tab_id: String,
    pub(crate) workspace: String,
    pub(crate) from_session_id: Option<SessionId>,
    pub(crate) from_label: String,
    pub(crate) raw_message: String,
    pub(crate) formatted: String,
    pub(crate) expected_program: ProgramKind,
    pub(crate) expected_live: Option<SessionId>,
    pub(crate) queued_at_ms: u64,
}

/// Serializable representation of the foreground program family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProgramKind {
    Shell,
    Claude,
    Codex,
    Agy,
}

impl From<Program> for ProgramKind {
    fn from(program: Program) -> Self {
        match program {
            Program::Shell => Self::Shell,
            Program::Claude => Self::Claude,
            Program::Codex => Self::Codex,
            Program::Agy => Self::Agy,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnqueueError {
    TooMany,
    TooLarge,
}

impl EnqueueError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::TooMany => "50 messages wait for this tab already; look at it first",
            Self::TooLarge => "message exceeds the 64 KiB limit",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WithdrawError {
    NotFound,
    NotSender,
}

impl WithdrawError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::NotFound => "no waiting message with that id",
            Self::NotSender => "only the sender can withdraw a waiting message",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GapOutcome {
    Started,
    TimedOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QueueAction {
    None,
    Deliver(QueuedMsg),
    FailTab {
        messages: Vec<QueuedMsg>,
        reason: &'static str,
    },
    GapTimedOut,
}

#[derive(Clone, Debug)]
struct AwaitingStart {
    started: bool,
    deadline: Instant,
}

#[derive(Default)]
struct TabQueue {
    messages: VecDeque<QueuedMsg>,
    in_flight: Option<QueuedMsg>,
    awaiting_start: Option<AwaitingStart>,
    retry_at: Option<Instant>,
    /// Set after an unclear delivery outcome; waits for agent to report
    /// `Running`/`Waiting` and return to `Idle`/`Done` before sending next.
    hold_until_idle: bool,
    hold_saw_busy: bool,
}

impl TabQueue {
    fn is_idle(&self) -> bool {
        self.messages.is_empty()
            && self.in_flight.is_none()
            && self.awaiting_start.is_none()
            && !self.hold_until_idle
    }
}

/// Snapshot of the current tab state passed into queue scheduling.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TabState {
    pub(crate) exists: bool,
    pub(crate) program: Program,
    pub(crate) reported: bool,
    pub(crate) status: Status,
    pub(crate) exited: bool,
    pub(crate) live: Option<SessionId>,
}

struct FinishedDelivery {
    tab_id: String,
    delivered: bool,
    retryable: bool,
    unclear: bool,
    reason: Option<String>,
    to_session_id: Option<SessionId>,
}

#[derive(Default)]
pub(crate) struct MsgQueue {
    tabs: HashMap<String, TabQueue>,
    finished: Arc<Mutex<Vec<FinishedDelivery>>>,
    timer_for: Option<Instant>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RestartLoad {
    pub(crate) queued: Vec<QueuedMsg>,
    pub(crate) failed_unknown: Vec<QueuedMsg>,
}

/// Persisted snapshot format (v2) keeping waiting messages, in-flight messages,
/// and active post-delivery start gaps.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedSnapshot {
    queued: Vec<QueuedMsg>,
    in_flight: Vec<QueuedMsg>,
    gaps: Vec<PersistedGap>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedGap {
    tab_id: String,
    started: bool,
    remaining_ms: u64,
}

/// Whether `answer` means nothing was typed and the message should remain
/// queued for retry rather than failing.
pub(crate) fn is_retryable_delivery(answer: deliver::Answer) -> bool {
    answer.passes()
        || matches!(
            answer,
            deliver::Answer::Not {
                why: deliver::Why::QuestionFirst | deliver::Why::OtherFirst,
                stashed: false
            }
        )
}

/// Whether `answer` has an unclear outcome (the message may have been typed
/// or submitted, or the user's draft may have been stashed).
pub(crate) fn is_unclear_delivery(answer: deliver::Answer) -> bool {
    matches!(
        answer,
        deliver::Answer::Not { stashed: true, .. }
            | deliver::Answer::Not {
                why: deliver::Why::NotRead
                    | deliver::Why::NotReady
                    | deliver::Why::NotShown
                    | deliver::Why::StillThere
                    | deliver::Why::Ended
                    | deliver::Why::TypedBehind,
                ..
            }
    )
}

/// Current wall-clock time in Unix milliseconds.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl MsgQueue {
    /// Whether a message sent to this tab should go through the message queue.
    /// Every reporting non-shell agent tab uses this single path (even when
    /// `Idle` or `Done`) so `in_flight` and the post-delivery start gap are
    /// always tracked. Shell tabs and non-reporting programs bypass it.
    pub(crate) fn should_queue(
        &self,
        _tab_id: &str,
        program: Program,
        reported: bool,
        _status: Status,
    ) -> bool {
        program != Program::Shell && reported
    }

    pub(crate) fn enqueue(&mut self, msg: QueuedMsg) -> Result<(), EnqueueError> {
        if msg.raw_message.len() > MAX_MESSAGE_BYTES {
            return Err(EnqueueError::TooLarge);
        }
        let q = self.tabs.entry(msg.tab_id.clone()).or_default();
        if q.messages.len() >= MAX_QUEUED_PER_TAB {
            return Err(EnqueueError::TooMany);
        }
        q.messages.push_back(msg);
        Ok(())
    }

    pub(crate) fn list_for_tab(&self, tab_id: &str) -> Vec<&QueuedMsg> {
        self.tabs
            .get(tab_id)
            .map(|q| q.messages.iter().collect())
            .unwrap_or_default()
    }

    pub(crate) fn count_for_tab(&self, tab_id: &str) -> usize {
        self.tabs.get(tab_id).map_or(0, |q| q.messages.len())
    }

    pub(crate) fn has_retry_block(&self, tab_id: &str) -> bool {
        self.tabs
            .get(tab_id)
            .is_some_and(|q| q.retry_at.is_some() || q.hold_until_idle)
    }

    pub(crate) fn oldest_queued_at_ms(&self, tab_id: &str) -> Option<u64> {
        self.tabs
            .get(tab_id)
            .and_then(|q| q.messages.front())
            .map(|m| m.queued_at_ms)
    }

    pub(crate) fn tab_ids(&self) -> Vec<String> {
        self.tabs.keys().cloned().collect()
    }

    pub(crate) fn take_next_for_tab(&mut self, tab_id: &str) -> Option<QueuedMsg> {
        let q = self.tabs.get_mut(tab_id)?;
        let taken = q.messages.pop_front();
        if q.is_idle() {
            self.tabs.remove(tab_id);
        }
        taken
    }

    pub(crate) fn withdraw(
        &mut self,
        id: u64,
        caller_session_id: Option<SessionId>,
    ) -> Result<QueuedMsg, WithdrawError> {
        let mut found_tab = None;
        let mut found_idx = None;
        for (tab_id, q) in &self.tabs {
            if let Some(pos) = q.messages.iter().position(|m| m.id == id) {
                found_tab = Some(tab_id.clone());
                found_idx = Some(pos);
                break;
            }
        }
        let (Some(tab_id), Some(pos)) = (found_tab, found_idx) else {
            return Err(WithdrawError::NotFound);
        };
        let q = self.tabs.get_mut(&tab_id).ok_or(WithdrawError::NotFound)?;
        let sender = q.messages[pos].from_session_id;
        if sender.is_none() || sender != caller_session_id {
            return Err(WithdrawError::NotSender);
        }
        let removed = q.messages.remove(pos).ok_or(WithdrawError::NotFound)?;
        if q.is_idle() {
            self.tabs.remove(&tab_id);
        }
        Ok(removed)
    }

    /// Observe a status report from `tab_id` to advance any active start gap
    /// or post-unclear-delivery hold.
    pub(crate) fn observe_status(
        &mut self,
        tab_id: &str,
        status: Status,
        now: Instant,
    ) -> Option<GapOutcome> {
        let q = self.tabs.get_mut(tab_id)?;
        if q.hold_until_idle {
            if matches!(status, Status::Running | Status::Waiting) {
                q.hold_saw_busy = true;
            } else if q.hold_saw_busy
                && matches!(status, Status::Idle | Status::Done | Status::Failed)
            {
                q.hold_until_idle = false;
                q.hold_saw_busy = false;
            }
        }
        let gap = q.awaiting_start.as_mut()?;
        if !gap.started && matches!(status, Status::Running | Status::Waiting) {
            gap.started = true;
            return Some(GapOutcome::Started);
        }
        if !gap.started && now >= gap.deadline {
            q.awaiting_start = None;
            return Some(GapOutcome::TimedOut);
        }
        None
    }

    /// Decide the next action for `tab_id` without modifying other tabs.
    pub(crate) fn next_action(
        &mut self,
        tab_id: &str,
        state: TabState,
        now: Instant,
    ) -> QueueAction {
        let Some(q) = self.tabs.get_mut(tab_id) else {
            return QueueAction::None;
        };
        if q.in_flight.is_some() {
            return QueueAction::None;
        }
        if q.messages.is_empty() {
            if let Some(gap) = q.awaiting_start.as_ref() {
                if !gap.started && now >= gap.deadline {
                    q.awaiting_start = None;
                    if q.is_idle() {
                        self.tabs.remove(tab_id);
                    }
                    return QueueAction::GapTimedOut;
                }
                if gap.started && matches!(state.status, Status::Idle | Status::Done) {
                    q.awaiting_start = None;
                    if q.is_idle() {
                        self.tabs.remove(tab_id);
                    }
                }
            }
            return QueueAction::None;
        }

        // Fail queued messages if the tab closed, exited to shell, or changed
        // program/session identity.
        let front = &q.messages[0];
        let fail_reason = if !state.exists {
            Some("the tab was closed")
        } else if state.exited || state.program == Program::Shell {
            Some("the program has ended")
        } else if ProgramKind::from(state.program) != front.expected_program {
            Some("the program changed")
        } else if front.expected_live.is_some() && state.live != front.expected_live {
            Some("the tab session changed")
        } else {
            None
        };
        if let Some(reason) = fail_reason {
            let messages: Vec<QueuedMsg> = q.messages.drain(..).collect();
            q.awaiting_start = None;
            q.retry_at = None;
            self.tabs.remove(tab_id);
            return QueueAction::FailTab { messages, reason };
        }

        // Handle post-unclear-delivery hold before sending the next message.
        if q.hold_until_idle {
            if matches!(state.status, Status::Running | Status::Waiting) {
                q.hold_saw_busy = true;
                return QueueAction::None;
            }
            if q.hold_saw_busy
                && matches!(state.status, Status::Idle | Status::Done | Status::Failed)
            {
                q.hold_until_idle = false;
                q.hold_saw_busy = false;
            } else {
                return QueueAction::None;
            }
        }

        // Handle post-delivery start gap before sending the next message.
        if let Some(gap) = q.awaiting_start.as_ref() {
            if gap.started {
                if matches!(state.status, Status::Running | Status::Waiting) {
                    return QueueAction::None;
                }
                // Agent started and returned to Idle/Done/Failed: clear gap and proceed.
                q.awaiting_start = None;
            } else if now >= gap.deadline {
                q.awaiting_start = None;
                return QueueAction::GapTimedOut;
            } else {
                return QueueAction::None;
            }
        }

        if let Some(retry_at) = q.retry_at {
            if now < retry_at {
                return QueueAction::None;
            }
            q.retry_at = None;
        }

        if !state.reported || !matches!(state.status, Status::Idle | Status::Done | Status::Failed)
        {
            return QueueAction::None;
        }

        let Some(msg) = q.messages.pop_front() else {
            return QueueAction::None;
        };
        q.in_flight = Some(msg.clone());
        QueueAction::Deliver(msg)
    }

    /// Record the completion of an in-flight delivery attempt.
    ///
    /// - If `delivered == true`: starts the post-delivery start gap.
    /// - If `delivered == false && retryable == true`: puts the message back at
    ///   the front of the queue with a backoff timer (never marks `failed`).
    /// - Otherwise: drops the in-flight message (caller marks it `failed`).
    pub(crate) fn finish_delivery(
        &mut self,
        tab_id: &str,
        delivered: bool,
        retryable: bool,
        now: Instant,
        gap_limit: Duration,
        retry_delay: Duration,
    ) -> Option<QueuedMsg> {
        let q = self.tabs.get_mut(tab_id)?;
        let msg = q.in_flight.take()?;
        if delivered {
            q.retry_at = None;
            q.awaiting_start = Some(AwaitingStart {
                started: false,
                deadline: now + gap_limit,
            });
            Some(msg)
        } else if retryable {
            q.messages.push_front(msg.clone());
            q.retry_at = Some(now + retry_delay);
            Some(msg)
        } else {
            if q.is_idle() {
                self.tabs.remove(tab_id);
            }
            Some(msg)
        }
    }

    /// Earliest instant a waiting tab needs a wake-up, or `None` when no timer
    /// is needed (zero extra wake-ups while idle or empty).
    pub(crate) fn next_wake_at(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) if cur <= t => cur,
                _ => t,
            });
        };
        for q in self.tabs.values() {
            if let Some(retry_at) = q.retry_at {
                consider(retry_at);
            }
            if let Some(gap) = q.awaiting_start.as_ref().filter(|g| !g.started) {
                consider(gap.deadline);
            }
        }
        earliest
    }

    /// Record an unclear delivery outcome: drop the in-flight message (never
    /// resend it) and hold the queue until the agent is observed busy and idle
    /// again.
    pub(crate) fn finish_delivery_unclear(
        &mut self,
        tab_id: &str,
        _now: Instant,
    ) -> Option<QueuedMsg> {
        let q = self.tabs.get_mut(tab_id)?;
        let msg = q.in_flight.take()?;
        q.retry_at = None;
        q.awaiting_start = None;
        q.hold_until_idle = true;
        q.hold_saw_busy = false;
        Some(msg)
    }

    /// Persist queued messages, in-flight messages, and active start gaps for
    /// restart/crash recovery using an atomic `0600` file in `dir`. Never logs
    /// message content.
    pub(crate) fn save_for_restart(&self, dir: &Path) -> Result<(), String> {
        let now = Instant::now();
        let snap = self.persisted_snapshot(now);
        write_snapshot_atomic(dir, &snap)
    }

    fn persisted_snapshot(&self, now: Instant) -> PersistedSnapshot {
        let queued: Vec<QueuedMsg> = self
            .tabs
            .values()
            .flat_map(|q| q.messages.iter().cloned())
            .collect();
        let in_flight: Vec<QueuedMsg> = self
            .tabs
            .values()
            .filter_map(|q| q.in_flight.clone())
            .collect();
        let gaps: Vec<PersistedGap> = self
            .tabs
            .iter()
            .filter_map(|(tab_id, q)| {
                let gap = q.awaiting_start.as_ref()?;
                let remaining_ms =
                    u64::try_from(gap.deadline.saturating_duration_since(now).as_millis())
                        .unwrap_or(u64::MAX);
                Some(PersistedGap {
                    tab_id: tab_id.clone(),
                    started: gap.started,
                    remaining_ms,
                })
            })
            .collect();
        PersistedSnapshot {
            queued,
            in_flight,
            gaps,
        }
    }

    /// Spawn a background write to keep the `0600` queue file current off the
    /// UI thread (review item #1).
    pub(crate) fn persist_async(&self, dir: std::path::PathBuf) {
        let snap = self.persisted_snapshot(Instant::now());
        let _ = std::thread::Builder::new()
            .name("msg-queue-save".into())
            .spawn(move || {
                if let Err(err) = write_snapshot_atomic(&dir, &snap) {
                    eprintln!("{CLI}: could not persist queued messages: {err}");
                }
            });
    }

    /// Read queued messages, in-flight messages (returned as `failed_unknown`),
    /// and active start gaps after a window start/restart, deleting the handoff
    /// file immediately so messages are never duplicated. Refuses symlinks,
    /// oversized files, and corrupt JSON without logging message content.
    pub(crate) fn load_snapshot_after_restart(&mut self, dir: &Path, now: Instant) -> RestartLoad {
        let target = dir.join(RESTART_FILE);
        let Ok(meta) = std::fs::symlink_metadata(&target) else {
            return RestartLoad::default();
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            eprintln!("{CLI}: refused restart queue file (not a regular file)");
            let _ = std::fs::remove_file(&target);
            return RestartLoad::default();
        }
        if meta.len() as usize > MAX_RESTART_FILE_BYTES {
            eprintln!("{CLI}: refused restart queue file (too large)");
            let _ = std::fs::remove_file(&target);
            return RestartLoad::default();
        }
        let Ok(bytes) = std::fs::read(&target) else {
            return RestartLoad::default();
        };
        let _ = std::fs::remove_file(&target);

        let snap: PersistedSnapshot = match serde_json::from_slice(&bytes) {
            Ok(snap) => snap,
            Err(_) => {
                // Fall back to legacy v1 array format if present.
                let Ok(legacy) = serde_json::from_slice::<Vec<QueuedMsg>>(&bytes) else {
                    eprintln!("{CLI}: ignored unreadable restart queue file");
                    return RestartLoad::default();
                };
                PersistedSnapshot {
                    queued: legacy,
                    in_flight: Vec::new(),
                    gaps: Vec::new(),
                }
            }
        };

        let mut restored = Vec::with_capacity(snap.queued.len());
        for msg in snap.queued {
            if self.enqueue(msg.clone()).is_ok() {
                restored.push(msg);
            }
        }
        for gap in snap.gaps {
            let q = self.tabs.entry(gap.tab_id).or_default();
            q.awaiting_start = Some(AwaitingStart {
                started: gap.started,
                deadline: now + Duration::from_millis(gap.remaining_ms),
            });
        }
        // Any in-flight message at restart time MUST be reported failed (unknown)
        // and MUST NOT be re-queued, and its tab keeps an active start gap so the
        // next queued message does not race right after restart.
        for msg in &snap.in_flight {
            let q = self.tabs.entry(msg.tab_id.clone()).or_default();
            q.awaiting_start.get_or_insert(AwaitingStart {
                started: false,
                deadline: now + START_GAP_LIMIT,
            });
        }
        RestartLoad {
            queued: restored,
            failed_unknown: snap.in_flight,
        }
    }

    /// Compatibility wrapper returning restored queued messages.
    #[cfg(test)]
    pub(crate) fn load_after_restart(&mut self, dir: &Path) -> Vec<QueuedMsg> {
        self.load_snapshot_after_restart(dir, Instant::now()).queued
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tabs.values().all(TabQueue::is_idle)
    }

    fn drain_finished(&mut self) -> Vec<FinishedDelivery> {
        let Ok(mut done) = self.finished.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *done)
    }

    fn has_finished(&self) -> bool {
        self.finished.lock().is_ok_and(|d| !d.is_empty())
    }
}

fn write_snapshot_atomic(dir: &Path, snap: &PersistedSnapshot) -> Result<(), String> {
    let target = dir.join(RESTART_FILE);
    if snap.queued.is_empty() && snap.in_flight.is_empty() && snap.gaps.is_empty() {
        let _ = std::fs::remove_file(&target);
        return Ok(());
    }
    let body = serde_json::to_vec(snap)
        .map_err(|err| format!("could not encode queued messages: {err}"))?;
    let tmp = dir.join(format!("{RESTART_FILE}.{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|err| format!("could not create restart queue file: {err}"))?;
    file.write_all(&body)
        .map_err(|err| format!("could not write restart queue file: {err}"))?;
    drop(file);
    std::fs::rename(&tmp, &target)
        .map_err(|err| format!("could not commit restart queue file: {err}"))?;
    Ok(())
}

impl Rusterm {
    /// Whether `move_queued_messages` has work right now (finished deliveries,
    /// status updates, expired timers, or an idle tab with a waiting message).
    pub(crate) fn msg_queue_is_due(&self, sessions: &Sessions) -> bool {
        if self.msg_queue.is_empty() && !self.msg_queue.has_finished() {
            return false;
        }
        if self.msg_queue.has_finished() {
            return true;
        }
        let now = Instant::now();
        for (tab_id, q) in &self.msg_queue.tabs {
            if q.in_flight.is_some() {
                continue;
            }
            let state = self.queue_tab_state(tab_id, sessions);
            if let Some(gap) = q.awaiting_start.as_ref() {
                if !gap.started && matches!(state.status, Status::Running | Status::Waiting) {
                    return true;
                }
                if !gap.started && now >= gap.deadline {
                    return true;
                }
                if gap.started && matches!(state.status, Status::Idle | Status::Done) {
                    return true;
                }
                continue;
            }
            if q.messages.is_empty() {
                continue;
            }
            let front = &q.messages[0];
            if !state.exists
                || state.exited
                || state.program == Program::Shell
                || ProgramKind::from(state.program) != front.expected_program
                || (front.expected_live.is_some() && state.live != front.expected_live)
            {
                return true;
            }
            if let Some(retry_at) = q.retry_at {
                if now < retry_at {
                    continue;
                }
            }
            if state.reported && matches!(state.status, Status::Idle | Status::Done) {
                return true;
            }
        }
        false
    }

    fn queue_tab_state(&self, tab_id: &str, sessions: &Sessions) -> TabState {
        let Some(place) = self.place_of(tab_id) else {
            return TabState {
                exists: false,
                program: Program::Shell,
                reported: false,
                status: Status::Idle,
                exited: false,
                live: None,
            };
        };
        let tab = self.tab_at(place);
        let live = tab.live.and_then(|id| sessions.live(id));
        let exited = tab.exit.is_some() || live.as_ref().is_some_and(|l| l.exit().is_some());
        TabState {
            exists: true,
            program: tab.program,
            reported: tab.reported,
            status: tab.status,
            exited,
            live: tab.live,
        }
    }

    /// Process completed queued deliveries, advance start gaps, fail closed/changed
    /// tabs, and start the next eligible delivery via `src/deliver.rs`.
    pub(crate) fn move_queued_messages(&mut self, sessions: &Sessions) {
        let now = Instant::now();
        let mut changed = false;
        for done in self.msg_queue.drain_finished() {
            changed = true;
            if done.unclear {
                if let Some(msg) = self.msg_queue.finish_delivery_unclear(&done.tab_id, now) {
                    settle_message_status(
                        msg.id,
                        done.to_session_id,
                        "failed",
                        done.reason.as_deref().or(Some(RESULT_UNKNOWN)),
                    );
                }
                continue;
            }
            let msg = self.msg_queue.finish_delivery(
                &done.tab_id,
                done.delivered,
                done.retryable,
                now,
                START_GAP_LIMIT,
                RETRY_DELAY,
            );
            if let Some(msg) = msg {
                if done.delivered {
                    settle_message_status(msg.id, done.to_session_id, "delivered", None);
                } else if !done.retryable {
                    settle_message_status(
                        msg.id,
                        done.to_session_id,
                        "failed",
                        done.reason.as_deref(),
                    );
                }
            }
        }

        let tab_ids = self.msg_queue.tab_ids();
        for tab_id in tab_ids {
            let state = self.queue_tab_state(&tab_id, sessions);
            let _ = self.msg_queue.observe_status(&tab_id, state.status, now);
            match self.msg_queue.next_action(&tab_id, state, now) {
                QueueAction::None => {}
                QueueAction::GapTimedOut => {
                    changed = true;
                    eprintln!(
                        "{CLI}: queued message start-gap timed out for tab {tab_id}; continuing"
                    );
                }
                QueueAction::FailTab { messages, reason } => {
                    changed = true;
                    for msg in messages {
                        settle_message_status(msg.id, state.live, "failed", Some(reason));
                    }
                }
                QueueAction::Deliver(msg) => {
                    changed = true;
                    self.spawn_queued_delivery(msg, state, sessions);
                }
            }
        }

        if changed {
            if let Some(dir) = crate::restart_window::data_dir() {
                self.msg_queue.persist_async(dir);
            }
        }
        self.schedule_queue_wake(now);
    }

    fn spawn_queued_delivery(&mut self, msg: QueuedMsg, state: TabState, sessions: &Sessions) {
        let Some(live_id) = state.live else {
            self.msg_queue.finish_delivery(
                &msg.tab_id,
                false,
                false,
                Instant::now(),
                START_GAP_LIMIT,
                RETRY_DELAY,
            );
            settle_message_status(msg.id, None, "failed", Some("the tab has no terminal"));
            return;
        };
        let Some(live) = sessions.live(live_id) else {
            self.msg_queue.finish_delivery(
                &msg.tab_id,
                false,
                false,
                Instant::now(),
                START_GAP_LIMIT,
                RETRY_DELAY,
            );
            settle_message_status(
                msg.id,
                Some(live_id),
                "failed",
                Some("the tab has no terminal"),
            );
            return;
        };
        let to = Arc::clone(live.transport());
        let finished = Arc::clone(&self.msg_queue.finished);
        let tx = self.starts.tx.clone();
        let tab_id = msg.tab_id.clone();
        let whom = match msg.expected_program {
            ProgramKind::Claude => For::Claude,
            _ => For::Anyone,
        };
        let message = Message {
            text: msg.formatted,
            paste: false,
            call: control::Call::default(),
            came: Instant::now(),
            whom,
            met: deliver::Met::default(),
        };
        let spawned = std::thread::Builder::new()
            .name("msg-queue-deliver".into())
            .spawn(move || {
                // Review item #8: re-check live agent status right before typing.
                if let (_exit, Some(status)) = to.program_status() {
                    if matches!(
                        status.state,
                        crate::terminal::State::Working | crate::terminal::State::Blocked
                    ) {
                        if let Ok(mut list) = finished.lock() {
                            list.push(FinishedDelivery {
                                tab_id,
                                delivered: false,
                                retryable: true,
                                unclear: false,
                                reason: Some("agent is busy".to_owned()),
                                to_session_id: Some(live_id),
                            });
                        }
                        if let Some(tx) = tx {
                            tx.send(Told::TextsAreLate);
                        }
                        return;
                    }
                }
                let end = Instant::now() + Duration::from_secs(5);
                let answer = deliver::deliver_until(&*to, &message, end);
                let delivered = matches!(answer, deliver::Answer::Sent(_));
                let unclear = !delivered && is_unclear_delivery(answer);
                let retryable = !delivered && !unclear && is_retryable_delivery(answer);
                let reason = answer.reason();
                if let Ok(mut list) = finished.lock() {
                    list.push(FinishedDelivery {
                        tab_id,
                        delivered,
                        retryable,
                        unclear,
                        reason,
                        to_session_id: Some(live_id),
                    });
                }
                if let Some(tx) = tx {
                    tx.send(Told::TextsAreLate);
                }
            });
        if let Err(error) = spawned {
            let reason = format!("cannot start a thread: {error}");
            self.msg_queue.finish_delivery(
                &msg.tab_id,
                false,
                false,
                Instant::now(),
                START_GAP_LIMIT,
                RETRY_DELAY,
            );
            settle_message_status(msg.id, Some(live_id), "failed", Some(&reason));
        }
    }

    /// Spawn a single one-shot wake timer only when a waiting tab has a
    /// pending retry or start-gap deadline. Zero wake-ups when empty.
    fn schedule_queue_wake(&mut self, now: Instant) {
        let Some(wake_at) = self.msg_queue.next_wake_at() else {
            self.msg_queue.timer_for = None;
            return;
        };
        if self
            .msg_queue
            .timer_for
            .is_some_and(|existing| existing <= wake_at && existing > now)
        {
            return;
        }
        let Some(tx) = self.starts.tx.clone() else {
            return;
        };
        self.msg_queue.timer_for = Some(wake_at);
        let delay = wake_at.saturating_duration_since(now);
        let _ = std::thread::Builder::new()
            .name("msg-queue-timer".into())
            .spawn(move || {
                std::thread::sleep(delay);
                tx.send(Told::TextsAreLate);
            });
    }
}

#[cfg(test)]
#[path = "msg_queue_tests.rs"]
mod tests;
