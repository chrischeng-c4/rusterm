//! Per-tab FIFO message queue for busy/waiting agent tabs (#510, Part 1).
//!
//! Every message to a reporting non-shell agent tab uses this single queue
//! path so `in_flight` and the post-delivery start gap are always tracked.
//! Idle tabs deliver immediately and wait for the real result; busy/waiting
//! tabs return `queued` with an id immediately. No background timer runs while
//! all queues are empty.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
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
/// How long an unclear-delivery hold waits while the agent remains Idle.
pub(crate) const HOLD_LIMIT: Duration = Duration::from_secs(30);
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

/// Optional one-shot channel for an idle-tab sender waiting for the real
/// delivery answer (`delivered` / `failed` with `reason`, `outcome`, `draft`).
pub(crate) type DirectReply = std::sync::mpsc::SyncSender<serde_json::Value>;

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
    /// Present only for an idle immediate delivery whose caller waits for the
    /// result (review item B). Never serialized.
    #[serde(skip)]
    pub(crate) direct_reply: Option<DirectReplyHandle>,
}

/// Wrapper around `DirectReply` implementing `Debug`/`PartialEq`/`Eq`.
#[derive(Clone)]
pub(crate) struct DirectReplyHandle(pub(crate) Arc<DirectReply>);

impl std::fmt::Debug for DirectReplyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectReplyHandle")
    }
}

impl PartialEq for DirectReplyHandle {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for DirectReplyHandle {}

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
    /// Set after an unclear delivery outcome; clears when the agent is seen
    /// busy and idle again, OR after `hold_deadline` expires (review item A).
    hold_until_idle: bool,
    hold_saw_busy: bool,
    hold_deadline: Option<Instant>,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RestartLoad {
    pub(crate) queued: Vec<QueuedMsg>,
    pub(crate) failed_unknown: Vec<QueuedMsg>,
}

/// Persisted snapshot format keeping waiting messages, in-flight messages,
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

/// Exhaustive check for unclear delivery outcomes (review item C — no `_`
/// wildcard so any new `deliver::Why` variant forces an explicit decision).
pub(crate) fn is_unclear_delivery(answer: deliver::Answer) -> bool {
    use deliver::Why;
    match answer {
        deliver::Answer::Sent(_) => false,
        deliver::Answer::Not { stashed: true, .. } => true,
        deliver::Answer::Not {
            why,
            stashed: false,
        } => match why {
            Why::NotRead
            | Why::NotReady
            | Why::NotShown
            | Why::StillThere
            | Why::Ended
            | Why::EndedTyped
            | Why::TypedBehind
            | Why::Unknown
            | Why::QuestionCame
            | Why::QuestionBehind
            | Why::ShellBehind
            | Why::MenuBehind
            | Why::OtherInput => true,
            Why::Question
            | Why::TwoDrafts
            | Why::ShellMode
            | Why::NoBox
            | Why::HalfWritten
            | Why::Menu
            | Why::Typing
            | Why::NotDrawn
            | Why::Full
            | Why::NoText
            | Why::NoStash
            | Why::TakesNothing
            | Why::KeepsBlank
            | Why::Slow
            | Why::QuestionFirst
            | Why::OtherFirst
            | Why::LostFirst
            | Why::HasDraft
            | Why::DraftThere
            | Why::NotReported(_)
            | Why::UnknownJob
            | Why::CommandLines
            | Why::EndedBlank
            | Why::Gone
            | Why::NoAnswer => false,
        },
    }
}

/// Current wall-clock time in Unix milliseconds.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct FinishedDelivery {
    tab_id: String,
    delivered: bool,
    retryable: bool,
    unclear: bool,
    reason: Option<String>,
    to_session_id: Option<SessionId>,
    reply_json: serde_json::Value,
}

/// Single-threaded monotonic background writer (review item D).
/// Coalesces rapid updates so only the newest snapshot is written and never
/// regresses to an older state. Supports `flush()` for quit/restart and
/// pre-typing durability.
#[derive(Default)]
struct WriterState {
    next_seq: u64,
    written_seq: u64,
    pending: Option<(u64, PathBuf, PersistedSnapshot)>,
    running: bool,
}

#[derive(Clone, Default)]
struct QueueWriter(Arc<(Mutex<WriterState>, Condvar)>);

impl QueueWriter {
    fn enqueue(&self, dir: PathBuf, snap: PersistedSnapshot) -> u64 {
        let (lock, cv) = &*self.0;
        let Ok(mut st) = lock.lock() else {
            return 0;
        };
        st.next_seq += 1;
        let seq = st.next_seq;
        st.pending = Some((seq, dir, snap));
        if !st.running {
            st.running = true;
            let shared = Arc::clone(&self.0);
            let _ = std::thread::Builder::new()
                .name("msg-queue-writer".into())
                .spawn(move || writer_loop(shared));
        }
        cv.notify_all();
        seq
    }

    fn flush(&self, target_seq: u64) {
        let (lock, cv) = &*self.0;
        let Ok(mut st) = lock.lock() else {
            return;
        };
        while st.written_seq < target_seq && st.running {
            let Ok(next) = cv.wait(st) else {
                break;
            };
            st = next;
        }
    }

    fn flush_all(&self) {
        let target = self.0 .0.lock().map(|s| s.next_seq).unwrap_or(0);
        if target > 0 {
            self.flush(target);
        }
    }
}

fn writer_loop(shared: Arc<(Mutex<WriterState>, Condvar)>) {
    let (lock, cv) = &*shared;
    loop {
        let job = {
            let Ok(mut st) = lock.lock() else {
                return;
            };
            match st.pending.take() {
                Some(job) => job,
                None => {
                    st.running = false;
                    cv.notify_all();
                    return;
                }
            }
        };
        let (seq, dir, snap) = job;
        if let Err(err) = write_snapshot_atomic(&dir, &snap, seq) {
            eprintln!("{CLI}: could not persist queued messages: {err}");
        }
        if let Ok(mut st) = lock.lock() {
            if seq > st.written_seq {
                st.written_seq = seq;
            }
            cv.notify_all();
        }
    }
}

#[derive(Default)]
pub(crate) struct MsgQueue {
    tabs: HashMap<String, TabQueue>,
    finished: Arc<Mutex<Vec<FinishedDelivery>>>,
    timer_for: Option<Instant>,
    writer: QueueWriter,
    gap_timeouts: u64,
}

impl MsgQueue {
    /// Every reporting non-shell agent tab uses this single path (even when
    /// `Idle`, `Done`, or `Failed`) so `in_flight` and the post-delivery start
    /// gap are always tracked. Shell tabs and non-reporting programs bypass it.
    pub(crate) fn should_queue(
        &self,
        _tab_id: &str,
        program: Program,
        reported: bool,
        _status: Status,
    ) -> bool {
        program != Program::Shell && reported
    }

    /// True if a message sent right now to `tab_id` can be handed over at once
    /// (tab is Idle/Done/Failed with no queued message, no in-flight delivery,
    /// no active start gap, and no unclear-delivery hold).
    pub(crate) fn can_deliver_immediately(&self, tab_id: &str, status: Status) -> bool {
        matches!(status, Status::Idle | Status::Done | Status::Failed)
            && self.tabs.get(tab_id).is_none_or(TabQueue::is_idle)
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

    #[cfg(test)]
    pub(crate) fn gap_timeouts_recorded(&self) -> u64 {
        self.gap_timeouts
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
            } else if (q.hold_saw_busy
                && matches!(status, Status::Idle | Status::Done | Status::Failed))
                || q.hold_deadline.is_some_and(|d| now >= d)
            {
                q.hold_until_idle = false;
                q.hold_saw_busy = false;
                q.hold_deadline = None;
            }
        }
        let gap = q.awaiting_start.as_mut()?;
        if !gap.started && matches!(status, Status::Running | Status::Waiting) {
            gap.started = true;
            return Some(GapOutcome::Started);
        }
        if !gap.started && now >= gap.deadline {
            q.awaiting_start = None;
            self.gap_timeouts += 1;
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
            if q.hold_until_idle {
                if matches!(state.status, Status::Running | Status::Waiting) {
                    q.hold_saw_busy = true;
                } else if (q.hold_saw_busy
                    && matches!(state.status, Status::Idle | Status::Done | Status::Failed))
                    || q.hold_deadline.is_some_and(|d| now >= d)
                {
                    q.hold_until_idle = false;
                    q.hold_saw_busy = false;
                    q.hold_deadline = None;
                }
            }
            if let Some(gap) = q.awaiting_start.as_ref() {
                if !gap.started && now >= gap.deadline {
                    q.awaiting_start = None;
                    self.gap_timeouts += 1;
                    if q.is_idle() {
                        self.tabs.remove(tab_id);
                    }
                    return QueueAction::GapTimedOut;
                }
                if gap.started
                    && matches!(state.status, Status::Idle | Status::Done | Status::Failed)
                {
                    q.awaiting_start = None;
                }
            }
            if q.is_idle() {
                self.tabs.remove(tab_id);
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
            q.hold_until_idle = false;
            q.hold_saw_busy = false;
            q.hold_deadline = None;
            self.tabs.remove(tab_id);
            return QueueAction::FailTab { messages, reason };
        }

        // Handle post-unclear-delivery hold before sending the next message.
        if q.hold_until_idle {
            if matches!(state.status, Status::Running | Status::Waiting) {
                q.hold_saw_busy = true;
                return QueueAction::None;
            }
            if (q.hold_saw_busy
                && matches!(state.status, Status::Idle | Status::Done | Status::Failed))
                || q.hold_deadline.is_some_and(|d| now >= d)
            {
                q.hold_until_idle = false;
                q.hold_saw_busy = false;
                q.hold_deadline = None;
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
                q.awaiting_start = None;
            } else if now >= gap.deadline {
                q.awaiting_start = None;
                self.gap_timeouts += 1;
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

    /// Record an unclear delivery outcome: drop the in-flight message (never
    /// resend it) and hold the queue until busy→idle OR `HOLD_LIMIT` elapses.
    pub(crate) fn finish_delivery_unclear(
        &mut self,
        tab_id: &str,
        now: Instant,
    ) -> Option<QueuedMsg> {
        let q = self.tabs.get_mut(tab_id)?;
        let msg = q.in_flight.take()?;
        q.retry_at = None;
        q.awaiting_start = None;
        q.hold_until_idle = true;
        q.hold_saw_busy = false;
        q.hold_deadline = Some(now + HOLD_LIMIT);
        Some(msg)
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
            if let Some(hold_deadline) = q.hold_deadline.filter(|_| q.hold_until_idle) {
                consider(hold_deadline);
            }
        }
        earliest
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

    /// Persist queued messages, in-flight messages, and active start gaps
    /// synchronously (atomic `0600` file). Never logs message content.
    pub(crate) fn save_for_restart(&self, dir: &Path) -> Result<(), String> {
        let seq = self
            .writer
            .enqueue(dir.to_path_buf(), self.persisted_snapshot(Instant::now()));
        if seq > 0 {
            self.writer.flush(seq);
        }
        Ok(())
    }

    /// Schedule a coalesced background write through the single monotonic writer.
    pub(crate) fn persist_async(&self, dir: PathBuf) -> u64 {
        self.writer
            .enqueue(dir, self.persisted_snapshot(Instant::now()))
    }

    /// Wait for the latest scheduled write (called on quit/restart and before
    /// typing the first key of an `in_flight` message).
    pub(crate) fn flush_persist(&self) {
        self.writer.flush_all();
    }

    /// Read queued messages, in-flight messages (returned as `failed_unknown`),
    /// and active start gaps after a window start/restart.
    ///
    /// **Review item E:** valid handoff files are kept on disk until the next
    /// state write replaces or removes them, so a second quit never loses them.
    /// Symlinks, oversized files, and corrupt files are refused, deleted, and
    /// logged without printing content.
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

        let snap: PersistedSnapshot = match serde_json::from_slice(&bytes) {
            Ok(snap) => snap,
            Err(_) => {
                let Ok(legacy) = serde_json::from_slice::<Vec<QueuedMsg>>(&bytes) else {
                    eprintln!("{CLI}: ignored unreadable restart queue file");
                    let _ = std::fs::remove_file(&target);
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

fn write_snapshot_atomic(dir: &Path, snap: &PersistedSnapshot, seq: u64) -> Result<(), String> {
    let target = dir.join(RESTART_FILE);
    if snap.queued.is_empty() && snap.in_flight.is_empty() && snap.gaps.is_empty() {
        let _ = std::fs::remove_file(&target);
        return Ok(());
    }
    let body = serde_json::to_vec(snap)
        .map_err(|err| format!("could not encode queued messages: {err}"))?;
    let tmp = dir.join(format!("{RESTART_FILE}.{}.{seq}.tmp", std::process::id()));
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

fn delivery_reply_json(answer: deliver::Answer, msg: &QueuedMsg) -> serde_json::Value {
    let mut val = crate::delivery(Ok(Some(answer)));
    val["id"] = msg.id.into();
    val["session_id"] = msg.expected_live.into();
    val["workspace"] = msg.workspace.clone().into();
    val
}

impl Rusterm {
    /// Whether `move_queued_messages` has work right now.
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
            // Review item A: wake during unclear-delivery hold on busy, idle-after-busy, or deadline.
            if q.hold_until_idle {
                if !q.hold_saw_busy && matches!(state.status, Status::Running | Status::Waiting) {
                    return true;
                }
                if q.hold_saw_busy
                    && matches!(state.status, Status::Idle | Status::Done | Status::Failed)
                {
                    return true;
                }
                if q.hold_deadline.is_some_and(|d| now >= d) {
                    return true;
                }
                continue;
            }
            if let Some(gap) = q.awaiting_start.as_ref() {
                if !gap.started && matches!(state.status, Status::Running | Status::Waiting) {
                    return true;
                }
                if !gap.started && now >= gap.deadline {
                    return true;
                }
                if gap.started
                    && matches!(state.status, Status::Idle | Status::Done | Status::Failed)
                {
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
            // Review item F: Status::Failed counts as a finished turn.
            if state.reported
                && matches!(state.status, Status::Idle | Status::Done | Status::Failed)
            {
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

    pub(crate) fn move_queued_messages(&mut self, sessions: &Sessions) {
        let now = Instant::now();
        let mut changed = false;
        for done in self.msg_queue.drain_finished() {
            changed = true;
            let msg = if done.unclear {
                self.msg_queue.finish_delivery_unclear(&done.tab_id, now)
            } else {
                self.msg_queue.finish_delivery(
                    &done.tab_id,
                    done.delivered,
                    done.retryable,
                    now,
                    START_GAP_LIMIT,
                    RETRY_DELAY,
                )
            };
            if let Some(msg) = msg {
                if done.delivered {
                    settle_message_status(msg.id, done.to_session_id, "delivered", None);
                    if let Some(reply) = msg.direct_reply {
                        let _ = reply.0.send(done.reply_json);
                    }
                } else if done.unclear {
                    let reason = done.reason.as_deref().unwrap_or(RESULT_UNKNOWN);
                    settle_message_status(msg.id, done.to_session_id, "failed", Some(reason));
                    if let Some(reply) = msg.direct_reply {
                        let _ = reply.0.send(done.reply_json);
                    }
                } else if !done.retryable {
                    settle_message_status(
                        msg.id,
                        done.to_session_id,
                        "failed",
                        done.reason.as_deref(),
                    );
                    if let Some(reply) = msg.direct_reply {
                        let _ = reply.0.send(done.reply_json);
                    }
                } else if let Some(reply) = msg.direct_reply {
                    // Direct waiter retries are surfaced directly if needed.
                    let _ = reply.0.send(done.reply_json);
                }
            }
        }

        let tab_ids = self.msg_queue.tab_ids();
        for tab_id in tab_ids {
            let state = self.queue_tab_state(&tab_id, sessions);
            // Review item H: record start-gap timeout explicitly.
            if matches!(
                self.msg_queue.observe_status(&tab_id, state.status, now),
                Some(GapOutcome::TimedOut)
            ) {
                changed = true;
                eprintln!("{CLI}: queued message start-gap timed out for tab {tab_id}; continuing");
            }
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
                        if let Some(reply) = &msg.direct_reply {
                            let val = serde_json::json!({
                                "id": msg.id,
                                "session_id": state.live,
                                "workspace": msg.workspace,
                                "status": "failed",
                                "reason": reason,
                            });
                            let _ = reply.0.send(val);
                        }
                    }
                }
                QueueAction::Deliver(msg) => {
                    changed = true;
                    // Review item D: persist `in_flight` BEFORE typing the first key.
                    if let Some(dir) = crate::restart_window::data_dir() {
                        let seq = self.msg_queue.persist_async(dir);
                        if seq > 0 {
                            self.msg_queue.writer.flush(seq);
                        }
                    }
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
        let fail_direct = |msg: &QueuedMsg, live_id: Option<SessionId>, reason: &str| {
            settle_message_status(msg.id, live_id, "failed", Some(reason));
            if let Some(reply) = &msg.direct_reply {
                let _ = reply.0.send(serde_json::json!({
                    "id": msg.id,
                    "session_id": live_id,
                    "workspace": msg.workspace,
                    "status": "failed",
                    "reason": reason,
                }));
            }
        };
        let Some(live_id) = state.live else {
            self.msg_queue.finish_delivery(
                &msg.tab_id,
                false,
                false,
                Instant::now(),
                START_GAP_LIMIT,
                RETRY_DELAY,
            );
            fail_direct(&msg, None, "the tab has no terminal");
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
            fail_direct(&msg, Some(live_id), "the tab has no terminal");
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
            text: msg.formatted.clone(),
            paste: false,
            call: control::Call::default(),
            came: Instant::now(),
            whom,
            met: deliver::Met::default(),
        };
        let msg_for_reply = msg.clone();
        let spawned = std::thread::Builder::new()
            .name("msg-queue-deliver".into())
            .spawn(move || {
                // Review item G: re-check working state before each slice of the 5 s window.
                let overall_end = Instant::now() + Duration::from_secs(5);
                let answer = loop {
                    if let (_exit, Some(status)) = to.program_status() {
                        if matches!(
                            status.state,
                            crate::terminal::State::Working | crate::terminal::State::Blocked
                        ) {
                            break deliver::Answer::Not {
                                why: deliver::Why::Question,
                                stashed: false,
                            };
                        }
                    }
                    let slice_end = overall_end.min(Instant::now() + Duration::from_millis(500));
                    let ans = deliver::deliver_until(&*to, &message, slice_end);
                    if matches!(ans, deliver::Answer::Sent(_))
                        || !is_retryable_delivery(ans)
                        || Instant::now() >= overall_end
                    {
                        break ans;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                };
                let delivered = matches!(answer, deliver::Answer::Sent(_));
                let unclear = !delivered && is_unclear_delivery(answer);
                let retryable = !delivered && !unclear && is_retryable_delivery(answer);
                let reason = answer.reason();
                let reply_json = delivery_reply_json(answer, &msg_for_reply);
                if let Ok(mut list) = finished.lock() {
                    list.push(FinishedDelivery {
                        tab_id,
                        delivered,
                        retryable,
                        unclear,
                        reason,
                        to_session_id: Some(live_id),
                        reply_json,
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
            fail_direct(&msg, Some(live_id), &reason);
        }
    }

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
