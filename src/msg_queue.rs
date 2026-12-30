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
}

impl TabQueue {
    fn is_idle(&self) -> bool {
        self.messages.is_empty() && self.in_flight.is_none() && self.awaiting_start.is_none()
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
    reason: Option<String>,
    to_session_id: Option<SessionId>,
}

#[derive(Default)]
pub(crate) struct MsgQueue {
    tabs: HashMap<String, TabQueue>,
    finished: Arc<Mutex<Vec<FinishedDelivery>>>,
    timer_for: Option<Instant>,
}

/// Current wall-clock time in Unix milliseconds.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl MsgQueue {
    /// Whether a message sent to this tab should wait in the queue instead of
    /// typing immediately. Shell tabs and non-reporting programs keep existing
    /// immediate behavior.
    pub(crate) fn should_queue(
        &self,
        tab_id: &str,
        program: Program,
        reported: bool,
        status: Status,
    ) -> bool {
        if program == Program::Shell || !reported {
            return false;
        }
        if matches!(status, Status::Running | Status::Waiting) {
            return true;
        }
        self.tabs.get(tab_id).is_some_and(|q| !q.is_idle())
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
        if sender.is_some() && sender != caller_session_id {
            return Err(WithdrawError::NotSender);
        }
        let removed = q.messages.remove(pos).ok_or(WithdrawError::NotFound)?;
        if q.is_idle() {
            self.tabs.remove(&tab_id);
        }
        Ok(removed)
    }

    /// Observe a status report from `tab_id` to advance any active start gap.
    pub(crate) fn observe_status(
        &mut self,
        tab_id: &str,
        status: Status,
        now: Instant,
    ) -> Option<GapOutcome> {
        let q = self.tabs.get_mut(tab_id)?;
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

        // Handle post-delivery start gap before sending the next message.
        if let Some(gap) = q.awaiting_start.as_ref() {
            if gap.started {
                if matches!(state.status, Status::Running | Status::Waiting) {
                    return QueueAction::None;
                }
                // Agent started and returned to Idle/Done: clear gap and proceed.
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

        if !state.reported || !matches!(state.status, Status::Idle | Status::Done) {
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

    /// Persist queued messages for window-only restart using an atomic `0600`
    /// file in `dir`. Never logs message content.
    pub(crate) fn save_for_restart(&self, dir: &Path) -> Result<(), String> {
        let all: Vec<&QueuedMsg> = self.tabs.values().flat_map(|q| q.messages.iter()).collect();
        let target = dir.join(RESTART_FILE);
        if all.is_empty() {
            let _ = std::fs::remove_file(&target);
            return Ok(());
        }
        let body = serde_json::to_vec(&all)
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

    /// Read queued messages after a window restart and immediately delete the
    /// handoff file so messages cannot be duplicated. Never logs content.
    pub(crate) fn load_after_restart(&mut self, dir: &Path) -> Vec<QueuedMsg> {
        let target = dir.join(RESTART_FILE);
        let Ok(bytes) = std::fs::read(&target) else {
            return Vec::new();
        };
        let _ = std::fs::remove_file(&target);
        let Ok(messages) = serde_json::from_slice::<Vec<QueuedMsg>>(&bytes) else {
            return Vec::new();
        };
        let mut restored = Vec::with_capacity(messages.len());
        for msg in messages {
            if self.enqueue(msg.clone()).is_ok() {
                restored.push(msg);
            }
        }
        restored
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
        for done in self.msg_queue.drain_finished() {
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
                    eprintln!(
                        "{CLI}: queued message start-gap timed out for tab {tab_id}; continuing"
                    );
                }
                QueueAction::FailTab { messages, reason } => {
                    for msg in messages {
                        settle_message_status(msg.id, state.live, "failed", Some(reason));
                    }
                }
                QueueAction::Deliver(msg) => self.spawn_queued_delivery(msg, state, sessions),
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
                let end = Instant::now() + Duration::from_secs(5);
                let answer = deliver::deliver_until(&*to, &message, end);
                let delivered = matches!(answer, deliver::Answer::Sent(_));
                let retryable = !delivered && answer.passes();
                let reason = answer.reason();
                if let Ok(mut list) = finished.lock() {
                    list.push(FinishedDelivery {
                        tab_id,
                        delivered,
                        retryable,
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
