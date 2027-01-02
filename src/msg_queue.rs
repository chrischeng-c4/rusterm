//! Per-tab FIFO message queue for busy/waiting agent tabs (#510, Part 1).
//!
//! Every reporting non-shell agent tab goes through one explicit state machine
//! ([`Phase`] + pure [`step`]). No background timer runs while all queues are
//! empty. Nothing is typed into a terminal until the `HandingOver` snapshot is
//! durably written to disk (within [`SAVE_TIMEOUT`]).

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::caller::Outcome;
use crate::deliver::{self, DeliverOr, For, Message};
use crate::input_box::{self, Content};
use crate::last_keys::LastKeys;
use crate::live::SessionId;
use crate::names::CLI;
use crate::sessions::Sessions;
use crate::start_on_show::Told;
use crate::terminal::{Snapshot, State};
use crate::{control, settle_message_status, Program, Rusterm, Status};

/// Maximum waiting messages per tab.
pub(crate) const MAX_QUEUED_PER_TAB: usize = 50;
/// Maximum UTF-8 byte length per message body.
pub(crate) const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// How long to wait for an agent to report `Running`/`Waiting` after handover.
pub(crate) const START_GAP_LIMIT: Duration = Duration::from_secs(30);
/// How long an unclear-delivery hold waits before checking the input box again.
pub(crate) const HOLD_LIMIT: Duration = Duration::from_secs(30);
/// Backoff when delivery is blocked or persistence fails.
pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(2);
/// Maximum backoff delay while a draft/prompt stays in the input box.
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
/// Hard cap for persistence waits (pre-typing, quit, and restart).
pub(crate) const SAVE_TIMEOUT: Duration = Duration::from_secs(2);
/// Total delivery attempt window while re-checking working state each try.
pub(crate) const DELIVERY_WINDOW: Duration = Duration::from_secs(5);
/// Maximum wait for an idle-tab `msg.send` caller (below the 15 s RPC limit).
pub(crate) const SENDER_WAIT_LIMIT: Duration = Duration::from_secs(6);
/// File name inside the channel data dir for window-restart handoff.
pub(crate) const RESTART_FILE: &str = "msg-queue-restart.json";
/// Exclusive lock file ensuring only one window reads/writes the saved queue.
pub(crate) const LOCK_FILE: &str = "msg-queue-restart.lock";
/// Maximum time a restarted window waits off-thread for the exiting window's lock.
pub(crate) const LOCK_WAIT_LIMIT: Duration = Duration::from_secs(2);
/// Hard size limit for the restart handoff file (fits 50 full 64 KiB messages
/// across many tabs when each message body is stored once).
pub(crate) const MAX_RESTART_FILE_BYTES: usize = 64 * 1024 * 1024;
/// Reason recorded when an in-flight message survives a window restart/crash.
pub(crate) const UNKNOWN_AFTER_RESTART: &str = "handed over before restart; result is not known";
/// Reason recorded when a delivery outcome is unclear/unknown.
pub(crate) const RESULT_UNKNOWN: &str = "result is not known";
/// Reason reported when saving `HandingOver` fails or times out.
pub(crate) const SAVE_FAILED_REASON: &str = "could not save queued message; will retry";

/// Non-blocking, at-most-once reply handle for an idle-tab sender waiting for
/// the real delivery answer (`delivered`, `queued`, `taken`, `withdrawn`, or
/// `failed` with optional `outcome: "unknown"`).
struct DirectReplyInner {
    sent: AtomicBool,
    tx: mpsc::SyncSender<serde_json::Value>,
}

/// Clone-safe wrapper around [`DirectReplyInner`]. Never serialized.
#[derive(Clone)]
pub(crate) struct DirectReplyHandle(Arc<DirectReplyInner>);

impl DirectReplyHandle {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<serde_json::Value>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (
            Self(Arc::new(DirectReplyInner {
                sent: AtomicBool::new(false),
                tx,
            })),
            rx,
        )
    }

    /// Sends at most one answer without ever blocking the caller thread.
    pub(crate) fn send_once(&self, value: serde_json::Value) {
        if !self.0.sent.swap(true, Ordering::AcqRel) {
            let _ = self.0.tx.try_send(value);
        }
    }
}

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

/// One waiting idle-tab sender sharing a common deadline in `msg.send`.
pub(crate) struct DirectWaiter {
    pub(crate) id: u64,
    pub(crate) session_id: Option<SessionId>,
    pub(crate) tab_id: String,
    pub(crate) name: String,
    pub(crate) workspace: String,
    pub(crate) rx: mpsc::Receiver<serde_json::Value>,
}

impl DirectWaiter {
    fn queued_fallback(self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "session_id": self.session_id,
            "tab_id": self.tab_id,
            "name": self.name,
            "workspace": self.workspace,
            "status": "queued",
            "reason": "still waiting in the queue",
        })
    }
}

/// Waits concurrently for all idle-tab senders against one shared `deadline`.
pub(crate) fn wait_for_replies(
    waiters: Vec<DirectWaiter>,
    deadline: Instant,
) -> Vec<serde_json::Value> {
    let mut results: Vec<Option<serde_json::Value>> = vec![None; waiters.len()];
    let mut pending = waiters.len();
    while pending > 0 {
        for (idx, waiter) in waiters.iter().enumerate() {
            if results[idx].is_some() {
                continue;
            }
            match waiter.rx.try_recv() {
                Ok(value) => {
                    results[idx] = Some(value);
                    pending -= 1;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    results[idx] = Some(serde_json::json!({
                        "id": waiter.id,
                        "session_id": waiter.session_id,
                        "tab_id": waiter.tab_id,
                        "name": waiter.name,
                        "workspace": waiter.workspace,
                        "status": "queued",
                        "reason": "still waiting in the queue",
                    }));
                    pending -= 1;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if pending == 0 {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let sleep = Duration::from_millis(10).min(deadline.saturating_duration_since(now));
        std::thread::sleep(sleep);
    }
    results
        .into_iter()
        .zip(waiters)
        .map(|(res, waiter)| res.unwrap_or_else(|| waiter.queued_fallback()))
        .collect()
}

/// Builds the prefixed terminal message from sender metadata and raw text.
pub(crate) fn format_message(
    from_label: &str,
    from_session_id: Option<SessionId>,
    raw_message: &str,
) -> String {
    match from_session_id {
        Some(sid) => format!("[Message from {from_label} (#{sid})] {raw_message}"),
        None => format!("[Message from {from_label}] {raw_message}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QueuedMsg {
    pub(crate) id: u64,
    pub(crate) profile_id: String,
    pub(crate) tab_id: String,
    pub(crate) workspace: String,
    pub(crate) from_session_id: Option<SessionId>,
    pub(crate) from_label: String,
    pub(crate) raw_message: String,
    /// Derived from `from_label`, `from_session_id`, and `raw_message` on load
    /// so each message body is persisted only once.
    #[serde(skip)]
    pub(crate) formatted: String,
    pub(crate) expected_program: ProgramKind,
    pub(crate) expected_live: Option<SessionId>,
    pub(crate) queued_at_ms: u64,
    /// Present only for an idle immediate delivery whose caller waits for the
    /// result. Never serialized.
    #[serde(skip)]
    pub(crate) direct_reply: Option<DirectReplyHandle>,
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

/// Why the tab is waiting to retry delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RetryReason {
    SaveFailed,
    Blocked,
    ScrolledUp,
}

/// Why an unclear-delivery hold is still active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HoldReason {
    Unknown,
    HasDraft,
    Unreadable,
    ScrolledUp,
}

impl HoldReason {
    pub(crate) fn label(self, scheduled: bool) -> &'static str {
        match (self, scheduled) {
            (Self::Unknown, _) => {
                "Previous delivery result unknown — waiting to check the input box."
            }
            (Self::HasDraft, true) => "Input box still has text — checking again in 30 s.",
            (Self::HasDraft, false) => {
                "Input box still has text — paused until a message waits or the agent runs."
            }
            (Self::Unreadable, true) => "Input box cannot be read — checking again in 30 s.",
            (Self::Unreadable, false) => {
                "Input box cannot be read — paused until a message waits or the agent runs."
            }
            (Self::ScrolledUp, true) => "The tab is scrolled up — checking again in 30 s.",
            (Self::ScrolledUp, false) => {
                "The tab is scrolled up — paused until a message waits or the agent runs."
            }
        }
    }
}

/// Result of checking the input box when a `Hold` or `Retry` check fires while idle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoxCheck {
    Empty,
    HasDraft,
    Unreadable,
    ScrolledUp,
}

/// Reads the live input box directly from `to.fresh_snapshot()` (never the
/// cached window mirror) without scrolling the user's view. A scrolled-up view
/// maps to [`BoxCheck::ScrolledUp`]; transport errors map to
/// [`BoxCheck::Unreadable`]. Uses the same rule as delivery, including
/// bracketed paste and `last_keys`.
fn check_box_from_transport(
    program: Program,
    to: &dyn crate::transport::SessionTransport,
) -> (BoxCheck, Option<&'static str>) {
    let screen = match to.fresh_snapshot() {
        Ok(screen) => screen,
        Err(_) => return (BoxCheck::Unreadable, Some(deliver::Why::NoBox.text())),
    };
    if screen.scroll_offset > 0 {
        return (BoxCheck::ScrolledUp, Some("the tab is scrolled up"));
    }
    let keys = to.last_keys();
    let now = Instant::now();
    check_box_state(program, &screen, &keys, now, now)
}

/// Reads whether the agent's input box is readable and empty, without
/// considering recent keys.
#[cfg(test)]
pub(crate) fn read_box_state(program: Program, screen: &Snapshot) -> BoxCheck {
    let now = Instant::now();
    check_box_state(program, screen, &LastKeys::default(), now, now).0
}

/// Reads whether the agent's input box is readable and empty using the same
/// rule as delivery (bracketed paste, open menu, and `last_keys`), returning
/// the existing obstacle sentence when blocked.
pub(crate) fn check_box_state(
    program: Program,
    screen: &Snapshot,
    keys: &LastKeys,
    came: Instant,
    now: Instant,
) -> (BoxCheck, Option<&'static str>) {
    match program {
        Program::Claude => {
            if !screen.bracketed_paste {
                return (
                    BoxCheck::Unreadable,
                    Some(deliver::Why::NoBox.queued_text()),
                );
            }
            match input_box::read(screen) {
                // Match deliver.rs: a menu blocks only beside a draft, never
                // beside an empty, unstashed box.
                Some(found) if found.content == Content::Empty && !found.stashed => {
                    (BoxCheck::Empty, None)
                }
                Some(found) if found.content == Content::Shell => (
                    BoxCheck::HasDraft,
                    Some(deliver::Why::ShellMode.queued_text()),
                ),
                Some(found) if found.stashed && matches!(found.content, Content::Draft(_)) => (
                    BoxCheck::HasDraft,
                    Some(deliver::Why::TwoDrafts.queued_text()),
                ),
                Some(found) if found.menu => {
                    (BoxCheck::HasDraft, Some(deliver::Why::Menu.queued_text()))
                }
                Some(_) => (
                    BoxCheck::HasDraft,
                    Some(deliver::Why::HasDraft.queued_text()),
                ),
                None => (
                    BoxCheck::Unreadable,
                    Some(deliver::Why::NoBox.queued_text()),
                ),
            }
        }
        Program::Codex | Program::Agy => {
            let Some(agent) = deliver::agent::AGENTS
                .iter()
                .find(|agent| agent.program == program)
            else {
                return (
                    BoxCheck::Unreadable,
                    Some(deliver::Why::NoBox.queued_text()),
                );
            };
            match deliver::agent::check_box(agent, screen, keys, came, now) {
                Ok(()) => (BoxCheck::Empty, None),
                Err(deliver::Why::NoBox) => (
                    BoxCheck::Unreadable,
                    Some(deliver::Why::NoBox.queued_text()),
                ),
                Err(why) => (BoxCheck::HasDraft, Some(why.queued_text())),
            }
        }
        Program::Shell => (
            BoxCheck::Unreadable,
            Some(deliver::Why::NoBox.queued_text()),
        ),
    }
}

/// Single state-machine phase for one tab. Replaces all separate boolean flags
/// and optional timers so states can never contradict each other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Ready,
    Saving(QueuedMsg),
    HandingOver(QueuedMsg),
    AwaitStart {
        deadline: Instant,
    },
    Working,
    Retry {
        at: Instant,
        reason: RetryReason,
        delay: Duration,
    },
    Hold {
        deadline: Option<Instant>,
        reason: HoldReason,
    },
}

/// Exponential retry backoff capped at [`MAX_RETRY_DELAY`] (2 -> 4 -> 8 -> 16 -> 30 s).
pub(crate) fn next_retry_delay(prev: Duration) -> Duration {
    prev.max(RETRY_DELAY).saturating_mul(2).min(MAX_RETRY_DELAY)
}

/// Snapshot of the current tab state passed into the pure state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TabState {
    pub(crate) exists: bool,
    pub(crate) program: Program,
    pub(crate) reported: bool,
    pub(crate) status: Status,
    pub(crate) exited: bool,
    pub(crate) live: Option<SessionId>,
    /// True when both background-work turn-end signs agree while `status` is
    /// `Running` (#567). Always false unless verified off the drawing thread.
    pub(crate) turn_over: bool,
}

/// Event fed into [`step`].
#[derive(Clone, Debug)]
pub(crate) enum StepEvent {
    Tick,
    Saved {
        msg_id: u64,
        result: Result<(), String>,
    },
    Delivered {
        msg_id: u64,
        delivered: bool,
        retryable: bool,
        unclear: bool,
        reason: Option<String>,
        to_session_id: Option<SessionId>,
        reply_json: serde_json::Value,
    },
    BoxChecked {
        result: BoxCheck,
    },
}

/// Side effect requested by [`step`]; executed by the window shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StepEffect {
    PopFront,
    PushFront(QueuedMsg),
    SaveForHandover(QueuedMsg),
    StartDelivery(QueuedMsg),
    FailTab {
        reason: &'static str,
    },
    FailMsg {
        msg: QueuedMsg,
        reason: &'static str,
    },
    SettleDelivered {
        msg: QueuedMsg,
        to_session_id: Option<SessionId>,
        reply_json: serde_json::Value,
    },
    SettleUnknown {
        msg: QueuedMsg,
        to_session_id: Option<SessionId>,
        reason: String,
        reply_json: serde_json::Value,
    },
    SettleFailed {
        msg: QueuedMsg,
        to_session_id: Option<SessionId>,
        reason: Option<String>,
        reply_json: serde_json::Value,
    },
    ReplyQueued {
        msg: QueuedMsg,
        reason: String,
    },
    LogGapTimeout,
    CheckBox,
}

fn is_idle(status: Status) -> bool {
    matches!(status, Status::Idle | Status::Done | Status::Failed)
}

fn is_busy(status: Status) -> bool {
    matches!(status, Status::Running | Status::Waiting)
}

/// Single handover rule (#567): idle, or `Running` with both background-work
/// turn-end signs confirmed.
fn may_send(state: TabState) -> bool {
    is_idle(state.status) || (state.status == Status::Running && state.turn_over)
}

fn tab_gone_or_shell(state: TabState) -> bool {
    !state.exists || state.exited || state.program == Program::Shell
}

fn fail_reason(front: &QueuedMsg, state: TabState) -> Option<&'static str> {
    if !state.exists {
        Some("the tab was closed")
    } else if state.exited || state.program == Program::Shell {
        Some("the program has ended")
    } else if ProgramKind::from(state.program) != front.expected_program {
        Some("the program changed")
    } else if front.expected_live.is_some() && state.live != front.expected_live {
        Some("the tab session changed")
    } else {
        None
    }
}

fn busy_reason(status: Status) -> &'static str {
    match status {
        Status::Running => "the agent is working",
        Status::Waiting => "the agent is waiting for an answer",
        Status::Idle | Status::Done | Status::Failed => "the agent is busy",
    }
}

fn without_reply(msg: &QueuedMsg) -> QueuedMsg {
    let mut copy = msg.clone();
    copy.direct_reply = None;
    copy
}

/// Pure transition function for one tab queue.
pub(crate) fn step(
    phase: Phase,
    event: StepEvent,
    front: Option<&QueuedMsg>,
    state: TabState,
    now: Instant,
) -> (Phase, Vec<StepEffect>) {
    match (phase, event) {
        (Phase::Ready, StepEvent::Tick) => {
            let Some(msg) = front else {
                return (Phase::Ready, Vec::new());
            };
            if let Some(reason) = fail_reason(msg, state) {
                return (Phase::Ready, vec![StepEffect::FailTab { reason }]);
            }
            if state.reported && may_send(state) {
                return (
                    Phase::Saving(msg.clone()),
                    vec![
                        StepEffect::PopFront,
                        StepEffect::SaveForHandover(msg.clone()),
                    ],
                );
            }
            (Phase::Ready, Vec::new())
        }
        (Phase::Saving(msg), StepEvent::Saved { msg_id, result }) if msg_id == msg.id => {
            if let Some(reason) = fail_reason(&msg, state) {
                return (Phase::Ready, vec![StepEffect::FailMsg { msg, reason }]);
            }
            if result.is_err() {
                return (
                    Phase::Retry {
                        at: now + RETRY_DELAY,
                        reason: RetryReason::SaveFailed,
                        delay: RETRY_DELAY,
                    },
                    vec![
                        StepEffect::PushFront(without_reply(&msg)),
                        StepEffect::ReplyQueued {
                            msg,
                            reason: SAVE_FAILED_REASON.to_owned(),
                        },
                    ],
                );
            }
            if !may_send(state) {
                return (
                    Phase::Ready,
                    vec![
                        StepEffect::PushFront(without_reply(&msg)),
                        StepEffect::ReplyQueued {
                            msg,
                            reason: busy_reason(state.status).to_owned(),
                        },
                    ],
                );
            }
            (
                Phase::HandingOver(msg.clone()),
                vec![StepEffect::StartDelivery(msg)],
            )
        }
        (
            Phase::HandingOver(msg),
            StepEvent::Delivered {
                msg_id,
                delivered,
                retryable,
                unclear,
                reason,
                to_session_id,
                reply_json,
            },
        ) if msg_id == msg.id => {
            if delivered {
                (
                    Phase::AwaitStart {
                        deadline: now + START_GAP_LIMIT,
                    },
                    vec![StepEffect::SettleDelivered {
                        msg,
                        to_session_id,
                        reply_json,
                    }],
                )
            } else if unclear {
                (
                    Phase::Hold {
                        deadline: front.is_some().then_some(now + HOLD_LIMIT),
                        reason: HoldReason::Unknown,
                    },
                    vec![StepEffect::SettleUnknown {
                        msg,
                        to_session_id,
                        reason: reason.unwrap_or_else(|| RESULT_UNKNOWN.to_owned()),
                        reply_json,
                    }],
                )
            } else if retryable {
                (
                    Phase::Retry {
                        at: now + RETRY_DELAY,
                        reason: RetryReason::Blocked,
                        delay: RETRY_DELAY,
                    },
                    vec![
                        StepEffect::PushFront(without_reply(&msg)),
                        StepEffect::ReplyQueued {
                            msg,
                            reason: reason
                                .unwrap_or_else(|| "input box is busy; will retry".to_owned()),
                        },
                    ],
                )
            } else {
                (
                    Phase::Ready,
                    vec![StepEffect::SettleFailed {
                        msg,
                        to_session_id,
                        reason,
                        reply_json,
                    }],
                )
            }
        }
        (Phase::AwaitStart { deadline }, StepEvent::Tick) => {
            if let Some(reason) = front.and_then(|f| fail_reason(f, state)) {
                return (Phase::Ready, vec![StepEffect::FailTab { reason }]);
            }
            if front.is_none() && tab_gone_or_shell(state) {
                return (Phase::Ready, Vec::new());
            }
            if state.status == Status::Running && state.turn_over {
                return (Phase::Ready, Vec::new());
            }
            if is_busy(state.status) {
                return (Phase::Working, Vec::new());
            }
            if now >= deadline {
                return (Phase::Ready, vec![StepEffect::LogGapTimeout]);
            }
            (Phase::AwaitStart { deadline }, Vec::new())
        }
        (Phase::Working, StepEvent::Tick) => {
            if let Some(reason) = front.and_then(|f| fail_reason(f, state)) {
                return (Phase::Ready, vec![StepEffect::FailTab { reason }]);
            }
            if front.is_none() && tab_gone_or_shell(state) {
                return (Phase::Ready, Vec::new());
            }
            if may_send(state) {
                return (Phase::Ready, Vec::new());
            }
            (Phase::Working, Vec::new())
        }
        (Phase::Retry { at, reason, delay }, StepEvent::Tick) => {
            let Some(msg) = front else {
                return (Phase::Ready, Vec::new());
            };
            if let Some(fail) = fail_reason(msg, state) {
                return (Phase::Ready, vec![StepEffect::FailTab { reason: fail }]);
            }
            if !may_send(state) {
                return (Phase::Ready, Vec::new());
            }
            if now >= at {
                if !state.reported || !may_send(state) {
                    return (Phase::Ready, Vec::new());
                }
                if matches!(reason, RetryReason::Blocked | RetryReason::ScrolledUp) {
                    let next_delay = next_retry_delay(delay);
                    return (
                        Phase::Retry {
                            at: now + next_delay,
                            reason,
                            delay: next_delay,
                        },
                        vec![StepEffect::CheckBox],
                    );
                }
                return (
                    Phase::Saving(msg.clone()),
                    vec![
                        StepEffect::PopFront,
                        StepEffect::SaveForHandover(msg.clone()),
                    ],
                );
            }
            (Phase::Retry { at, reason, delay }, Vec::new())
        }
        (
            Phase::Retry {
                at,
                reason: _,
                delay,
            },
            StepEvent::BoxChecked { result },
        ) => match result {
            BoxCheck::Empty => {
                let Some(msg) = front else {
                    return (Phase::Ready, Vec::new());
                };
                if let Some(fail) = fail_reason(msg, state) {
                    return (Phase::Ready, vec![StepEffect::FailTab { reason: fail }]);
                }
                if state.reported && may_send(state) {
                    return (
                        Phase::Saving(msg.clone()),
                        vec![
                            StepEffect::PopFront,
                            StepEffect::SaveForHandover(msg.clone()),
                        ],
                    );
                }
                (Phase::Ready, Vec::new())
            }
            BoxCheck::ScrolledUp => (
                Phase::Retry {
                    at,
                    reason: RetryReason::ScrolledUp,
                    delay,
                },
                Vec::new(),
            ),
            BoxCheck::HasDraft | BoxCheck::Unreadable => (
                Phase::Retry {
                    at,
                    reason: RetryReason::Blocked,
                    delay,
                },
                Vec::new(),
            ),
        },
        (Phase::Hold { deadline, reason }, StepEvent::Tick) => {
            if let Some(fail) = front.and_then(|f| fail_reason(f, state)) {
                return (Phase::Ready, vec![StepEffect::FailTab { reason: fail }]);
            }
            if front.is_none() && tab_gone_or_shell(state) {
                return (Phase::Ready, Vec::new());
            }
            if !may_send(state) {
                return (Phase::Working, Vec::new());
            }
            match deadline {
                None if front.is_some() => (
                    Phase::Hold {
                        deadline: Some(now + HOLD_LIMIT),
                        reason,
                    },
                    vec![StepEffect::CheckBox],
                ),
                Some(d) if now >= d => (
                    Phase::Hold {
                        deadline: front.is_some().then_some(now + HOLD_LIMIT),
                        reason,
                    },
                    vec![StepEffect::CheckBox],
                ),
                _ => (Phase::Hold { deadline, reason }, Vec::new()),
            }
        }
        (Phase::Hold { .. }, StepEvent::BoxChecked { result }) => match result {
            BoxCheck::Empty => (Phase::Ready, Vec::new()),
            BoxCheck::HasDraft => (
                Phase::Hold {
                    deadline: front.is_some().then_some(now + HOLD_LIMIT),
                    reason: HoldReason::HasDraft,
                },
                Vec::new(),
            ),
            BoxCheck::Unreadable => (
                Phase::Hold {
                    deadline: front.is_some().then_some(now + HOLD_LIMIT),
                    reason: HoldReason::Unreadable,
                },
                Vec::new(),
            ),
            BoxCheck::ScrolledUp => (
                Phase::Hold {
                    deadline: front.is_some().then_some(now + HOLD_LIMIT),
                    reason: HoldReason::ScrolledUp,
                },
                Vec::new(),
            ),
        },
        (phase, _) => (phase, Vec::new()),
    }
}

/// Pure due check derived solely from [`Phase`], queue head, tab state, and clock.
pub(crate) fn phase_is_due(
    phase: &Phase,
    front: Option<&QueuedMsg>,
    state: TabState,
    now: Instant,
) -> bool {
    match phase {
        Phase::Ready => front.is_some_and(|msg| {
            fail_reason(msg, state).is_some() || (state.reported && may_send(state))
        }),
        Phase::Saving(_) | Phase::HandingOver(_) => false,
        Phase::AwaitStart { deadline } => {
            front.is_some_and(|f| fail_reason(f, state).is_some())
                || (front.is_none() && tab_gone_or_shell(state))
                || is_busy(state.status)
                || now >= *deadline
        }
        Phase::Working => {
            front.is_some_and(|f| fail_reason(f, state).is_some())
                || (front.is_none() && tab_gone_or_shell(state))
                || may_send(state)
        }
        Phase::Retry { at, .. } => {
            front.is_none()
                || front.is_some_and(|f| fail_reason(f, state).is_some())
                || !may_send(state)
                || now >= *at
        }
        Phase::Hold { deadline, .. } => {
            front.is_some_and(|f| fail_reason(f, state).is_some())
                || (front.is_none() && tab_gone_or_shell(state))
                || !may_send(state)
                || match deadline {
                    Some(d) => now >= *d,
                    None => front.is_some(),
                }
        }
    }
}

/// Pure wake-up deadline derived solely from [`Phase`].
pub(crate) fn phase_next_wake(phase: &Phase) -> Option<Instant> {
    match phase {
        Phase::Ready | Phase::Saving(_) | Phase::HandingOver(_) | Phase::Working => None,
        Phase::AwaitStart { deadline } => Some(*deadline),
        Phase::Hold { deadline, .. } => *deadline,
        Phase::Retry { at, .. } => Some(*at),
    }
}

/// Compact representation of the persistable part of a tab's state.
/// Ignores transient backoff/box-check deadlines so retrying a persistent draft
/// never causes needless disk writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PersistKey {
    Ready(usize),
    Saving(u64, usize),
    HandingOver(u64, usize),
    AwaitStart(usize),
    Working(usize),
    /// `Retry` is not persisted in `PersistedSnapshot`, so changing between
    /// `Blocked`, `ScrolledUp`, and `SaveFailed` must not trigger a disk write.
    Retry(usize),
    Hold(HoldReason, usize),
}

fn phase_persist_key(phase: &Phase, len: usize) -> PersistKey {
    match phase {
        Phase::Ready => PersistKey::Ready(len),
        Phase::Saving(msg) => PersistKey::Saving(msg.id, len),
        Phase::HandingOver(msg) => PersistKey::HandingOver(msg.id, len),
        Phase::AwaitStart { .. } => PersistKey::AwaitStart(len),
        Phase::Working => PersistKey::Working(len),
        Phase::Retry { .. } => PersistKey::Retry(len),
        Phase::Hold { reason, .. } => PersistKey::Hold(*reason, len),
    }
}

fn should_persist_step(
    prev: Option<PersistKey>,
    next: Option<PersistKey>,
    effects: &[StepEffect],
) -> bool {
    if effects.iter().any(|e| {
        matches!(
            e,
            StepEffect::PopFront
                | StepEffect::PushFront(_)
                | StepEffect::FailMsg { .. }
                | StepEffect::SettleDelivered { .. }
                | StepEffect::SettleUnknown { .. }
                | StepEffect::SettleFailed { .. }
                | StepEffect::LogGapTimeout
        )
    }) {
        // `SaveForHandover` enqueues its own snapshot immediately afterward.
        return !effects
            .iter()
            .any(|e| matches!(e, StepEffect::SaveForHandover(_)));
    }
    if effects
        .iter()
        .any(|e| matches!(e, StepEffect::SaveForHandover(_)))
    {
        return false;
    }
    prev != next
}

struct TabQueue {
    messages: VecDeque<QueuedMsg>,
    phase: Phase,
    /// Current retry delay for the head message (`msg_id`, `delay`), kept
    /// across `Retry -> BoxChecked(Empty) -> Saving -> HandingOver -> Delivered`
    /// so backoff grows even when the box check disagrees with delivery (#560).
    retry_backoff: Option<(u64, Duration)>,
    /// Single delivery object for the in-flight `HandingOver` attempt (#567).
    active_handover: Option<Arc<deliver::Handover>>,
    /// Timestamp (Unix ns) when the tab was last observed in a busy state
    /// (`!may_send`) during `Phase::HandingOver`. Only counts for skipping
    /// `AwaitStart` when `enter_sent_ns > 0 && last_busy_ns >= enter_sent_ns`.
    last_busy_ns: u64,
}

impl Default for TabQueue {
    fn default() -> Self {
        Self {
            messages: VecDeque::new(),
            phase: Phase::Ready,
            retry_backoff: None,
            active_handover: None,
            last_busy_ns: 0,
        }
    }
}

/// Whether `Phase::HandingOver` should observe `state` right now to record
/// `last_busy_ns` once per pre-Enter foreign turn or once after Enter.
fn handover_needs_busy_mark(q: &TabQueue, state: TabState) -> bool {
    if !matches!(q.phase, Phase::HandingOver(_)) || !is_busy(state.status) || may_send(state) {
        return false;
    }
    let enter_ns = q.active_handover.as_ref().map_or(0, |h| h.enter_sent_ns());
    if enter_ns > 0 {
        q.last_busy_ns < enter_ns
    } else {
        q.last_busy_ns == 0
    }
}

impl TabQueue {
    fn is_idle(&self) -> bool {
        self.messages.is_empty() && matches!(self.phase, Phase::Ready)
    }

    fn has_pending_work(&self) -> bool {
        !self.messages.is_empty() || matches!(self.phase, Phase::Saving(_) | Phase::HandingOver(_))
    }

    fn reserved_len(&self) -> usize {
        self.messages.len()
            + usize::from(matches!(
                self.phase,
                Phase::Saving(_) | Phase::HandingOver(_)
            ))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RestartLoad {
    pub(crate) queued: Vec<QueuedMsg>,
    pub(crate) failed_unknown: Vec<QueuedMsg>,
    pub(crate) failed_rejected: Vec<(QueuedMsg, &'static str)>,
}

/// Persisted snapshot format keeping waiting messages, in-flight messages,
/// active start gaps, working flags, and unclear-delivery holds.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct PersistedSnapshot {
    pub(crate) queued: Vec<QueuedMsg>,
    pub(crate) in_flight: Vec<QueuedMsg>,
    pub(crate) gaps: Vec<PersistedGap>,
    #[serde(default)]
    pub(crate) holds: Vec<PersistedHold>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedGap {
    tab_id: String,
    started: bool,
    remaining_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedHold {
    tab_id: String,
    #[serde(default)]
    remaining_ms: Option<u64>,
    reason: HoldReason,
}

/// Exhaustive check for unclear delivery outcomes (no `_` wildcard so any new
/// `deliver::Why` variant forces an explicit decision).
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
            | Why::ScrolledUp
            | Why::Working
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

/// Exhaustive check for retryable outcomes where nothing was typed and the
/// message stays queued. `NotReported` and `UnknownJob` are NOT retryable in
/// the queue so stale/unreported tabs fail cleanly instead of hanging.
pub(crate) fn is_retryable_delivery(answer: deliver::Answer) -> bool {
    use deliver::Why;
    match answer {
        deliver::Answer::Sent(_) => false,
        deliver::Answer::Not { stashed: true, .. } => false,
        deliver::Answer::Not {
            why,
            stashed: false,
        } => match why {
            Why::Question
            | Why::TwoDrafts
            | Why::ShellMode
            | Why::NoBox
            | Why::HalfWritten
            | Why::Menu
            | Why::Typing
            | Why::ScrolledUp
            | Why::Working
            | Why::NotDrawn
            | Why::Full
            | Why::HasDraft
            | Why::DraftThere
            | Why::Slow
            | Why::QuestionFirst
            | Why::OtherFirst => true,
            Why::NotReported(_)
            | Why::UnknownJob
            | Why::NoText
            | Why::NoStash
            | Why::TakesNothing
            | Why::KeepsBlank
            | Why::LostFirst
            | Why::CommandLines
            | Why::EndedBlank
            | Why::Gone
            | Why::NoAnswer
            | Why::NotRead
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
            | Why::OtherInput => false,
        },
    }
}

/// Current wall-clock time in Unix milliseconds.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct PendingEvent {
    tab_id: String,
    event: StepEvent,
    /// Existing obstacle sentence for `msg history` when a box check blocks.
    reason: Option<String>,
}

type WriteFn = Arc<dyn Fn(&Path, &PersistedSnapshot, u64) -> Result<(), String> + Send + Sync>;
type SpawnFn = Arc<dyn Fn(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()> + Send + Sync>;

/// Single-threaded monotonic background writer returning real `Result` outcomes
/// with bounded waits and no hang when spawning fails.
#[derive(Default)]
struct WriterState {
    next_seq: u64,
    written_seq: u64,
    done_seq: u64,
    last_error: Option<String>,
    pending: Option<(u64, PathBuf, PersistedSnapshot)>,
    running: bool,
}

#[derive(Clone)]
pub(crate) struct QueueWriter {
    shared: Arc<(Mutex<WriterState>, Condvar)>,
    write_fn: WriteFn,
    spawn_fn: SpawnFn,
}

impl Default for QueueWriter {
    fn default() -> Self {
        Self::with_hooks(
            Arc::new(write_snapshot_atomic),
            Arc::new(|job| {
                std::thread::Builder::new()
                    .name("msg-queue-writer".into())
                    .spawn(job)
                    .map(|_| ())
            }),
        )
    }
}

impl QueueWriter {
    pub(crate) fn with_hooks(write_fn: WriteFn, spawn_fn: SpawnFn) -> Self {
        Self {
            shared: Arc::new((Mutex::new(WriterState::default()), Condvar::new())),
            write_fn,
            spawn_fn,
        }
    }

    pub(crate) fn enqueue(&self, dir: PathBuf, snap: PersistedSnapshot) -> Result<u64, String> {
        let (lock, cv) = &*self.shared;
        let mut st = lock
            .lock()
            .map_err(|_| "writer state unavailable".to_owned())?;
        st.next_seq += 1;
        let seq = st.next_seq;
        st.pending = Some((seq, dir, snap));
        if !st.running {
            st.running = true;
            let shared = Arc::clone(&self.shared);
            let write_fn = Arc::clone(&self.write_fn);
            if let Err(err) = (self.spawn_fn)(Box::new(move || writer_loop(shared, write_fn))) {
                let message = format!("cannot start writer thread: {err}");
                st.running = false;
                st.pending = None;
                st.done_seq = seq;
                st.last_error = Some(message.clone());
                cv.notify_all();
                return Err(message);
            }
        }
        cv.notify_all();
        Ok(seq)
    }

    pub(crate) fn wait_for(&self, target_seq: u64, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut st = lock
            .lock()
            .map_err(|_| "writer state unavailable".to_owned())?;
        while st.written_seq < target_seq && st.done_seq < target_seq && st.running {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("timed out saving queued messages".to_owned());
            }
            let (next, waited) = cv
                .wait_timeout(st, remaining)
                .map_err(|_| "writer state unavailable".to_owned())?;
            st = next;
            if waited.timed_out()
                && st.written_seq < target_seq
                && st.done_seq < target_seq
                && st.running
            {
                return Err("timed out saving queued messages".to_owned());
            }
        }
        if st.written_seq >= target_seq {
            Ok(())
        } else {
            Err(st
                .last_error
                .clone()
                .unwrap_or_else(|| "could not save queued messages".to_owned()))
        }
    }

    pub(crate) fn enqueue_and_wait(
        &self,
        dir: PathBuf,
        snap: PersistedSnapshot,
        timeout: Duration,
    ) -> Result<(), String> {
        let seq = self.enqueue(dir, snap)?;
        self.wait_for(seq, timeout)
    }

    pub(crate) fn flush_with_timeout(&self, timeout: Duration) -> Result<(), String> {
        let target = {
            let Ok(st) = self.shared.0.lock() else {
                return Err("writer state unavailable".to_owned());
            };
            st.next_seq
        };
        if target == 0 {
            return Ok(());
        }
        self.wait_for(target, timeout)
    }
}

struct RunningGuard(Arc<(Mutex<WriterState>, Condvar)>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.0;
        if let Ok(mut st) = lock.lock() {
            if st.running {
                st.running = false;
                if st.done_seq < st.next_seq {
                    st.done_seq = st.next_seq;
                    st.last_error
                        .get_or_insert_with(|| "writer thread stopped".to_owned());
                }
            }
            cv.notify_all();
        }
    }
}

fn writer_loop(shared: Arc<(Mutex<WriterState>, Condvar)>, write_fn: WriteFn) {
    let _guard = RunningGuard(Arc::clone(&shared));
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
        let outcome = write_fn(&dir, &snap, seq);
        if let Err(err) = &outcome {
            eprintln!("{CLI}: could not persist queued messages: {err}");
        }
        if let Ok(mut st) = lock.lock() {
            if seq > st.done_seq {
                st.done_seq = seq;
            }
            match outcome {
                Ok(()) => {
                    if seq > st.written_seq {
                        st.written_seq = seq;
                    }
                    st.last_error = None;
                }
                Err(err) => {
                    st.last_error = Some(err);
                }
            }
            cv.notify_all();
        }
    }
}

#[derive(Default)]
struct StoreOwner {
    /// Directory beside the saved tab file (`file` is `Some`), remembered
    /// before the lock is taken. `None` when the window keeps no tabs or after
    /// another window already holds the lock.
    candidate_dir: Option<PathBuf>,
    /// Set only once this window actually holds the exclusive `LOCK_FILE`.
    dir: Option<PathBuf>,
    _lock: Option<std::fs::File>,
}

struct PendingStoreLock {
    dir: PathBuf,
    lock: std::fs::File,
}

fn try_acquire_store_lock(dir: &Path) -> Result<Option<std::fs::File>, String> {
    let lock_path = dir.join(LOCK_FILE);
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err("queue lock path is not a regular file".to_owned());
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|err| format!("could not open queue lock file: {err}"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(format!("could not lock queue file: {err}")),
    }
}

/// One waiting `Running` tab watched for background-work turn-end signs (#567).
#[derive(Clone)]
struct WatchTarget {
    tab_id: String,
    session_id: SessionId,
    program: Program,
    watch_gen: u64,
    sessions_dir: Option<PathBuf>,
    turn_over_dir: Option<PathBuf>,
    transport: Arc<dyn crate::transport::SessionTransport>,
}

#[derive(Default)]
struct WatchState {
    targets: Vec<WatchTarget>,
    running: bool,
}

type WatchResults = Arc<Mutex<Vec<(String, u64, Option<crate::turn_over::Confirmed>)>>>;

#[cfg(test)]
type WatchExitGate = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

#[derive(Default)]
pub(crate) struct MsgQueue {
    tabs: HashMap<String, TabQueue>,
    pending_events: Arc<Mutex<Vec<PendingEvent>>>,
    pending_lock: Arc<Mutex<Option<PendingStoreLock>>>,
    store: StoreOwner,
    timer_for: Option<Instant>,
    writer: QueueWriter,
    gap_timeouts: u64,
    turn_over_cache: HashMap<String, crate::turn_over::Confirmed>,
    turn_over_gen: u64,
    watch_gens: HashMap<String, u64>,
    active_watch_keys: Vec<(String, SessionId, Program)>,
    watch_state: Arc<Mutex<WatchState>>,
    watch_results: WatchResults,
    #[cfg(test)]
    watch_exit_gate: WatchExitGate,
    #[cfg(test)]
    pub(crate) turn_over_dir_override: Option<PathBuf>,
    #[cfg(test)]
    pub(crate) sessions_dir_override: Option<PathBuf>,
}

impl MsgQueue {
    /// Directory where this window persists its queue, or `None` when the
    /// window has no saved layout file, has not saved a message yet, or
    /// another window holds the lock.
    pub(crate) fn store_dir(&self) -> Option<PathBuf> {
        self.store.dir.clone()
    }

    /// Returns the persistence directory, lazily acquiring `LOCK_FILE` when
    /// the first message is saved. Returns `None` (keeping this window purely
    /// in memory) when no layout file is configured or another window holds
    /// the lock.
    pub(crate) fn ensure_store_dir(&mut self) -> Option<PathBuf> {
        if let Some(dir) = &self.store.dir {
            return Some(dir.clone());
        }
        let dir = self.store.candidate_dir.take()?;
        match try_acquire_store_lock(&dir) {
            Ok(Some(lock)) => {
                // Another window may have written a saved queue after we
                // started with an empty folder. Release the lock, leave its
                // file untouched, and keep our queue only in memory.
                match std::fs::symlink_metadata(dir.join(RESTART_FILE)) {
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    _ => {
                        drop(lock);
                        return None;
                    }
                }
                self.store = StoreOwner {
                    candidate_dir: Some(dir.clone()),
                    dir: Some(dir.clone()),
                    _lock: Some(lock),
                };
                Some(dir)
            }
            Ok(None) => None,
            Err(err) => {
                eprintln!("{CLI}: {err}");
                None
            }
        }
    }

    fn has_pending_lock(&self) -> bool {
        self.pending_lock.lock().is_ok_and(|p| p.is_some())
    }

    fn take_pending_lock(&self) -> Option<PendingStoreLock> {
        self.pending_lock.lock().ok().and_then(|mut p| p.take())
    }
    /// Every reporting non-shell agent tab uses this single queue path (even
    /// when idle) so handover, persistence, and the start gap are always
    /// tracked. Shell and non-reporting programs bypass it.
    pub(crate) fn should_queue(
        &self,
        _tab_id: &str,
        program: Program,
        reported: bool,
        _status: Status,
    ) -> bool {
        program != Program::Shell && reported
    }

    /// True if a message sent right now to `tab_id` can start handing over at
    /// once (tab is idle and has no waiting messages or active phase).
    pub(crate) fn can_deliver_immediately(&self, tab_id: &str, status: Status) -> bool {
        is_idle(status) && self.tabs.get(tab_id).is_none_or(TabQueue::is_idle)
    }

    /// Human-readable reason why a newly queued message waits right now.
    pub(crate) fn queued_reason(&self, tab_id: &str, status: Status) -> &'static str {
        if let Some(q) = self.tabs.get(tab_id) {
            if let Some(block) = self.block_reason(tab_id) {
                return block;
            }
            match q.phase {
                Phase::Saving(_) | Phase::HandingOver(_) | Phase::AwaitStart { .. } => {
                    return "an earlier message is being handed over";
                }
                Phase::Working => return "the agent is working",
                Phase::Ready if !q.messages.is_empty() => {
                    return "earlier messages are waiting for this tab";
                }
                Phase::Ready | Phase::Retry { .. } | Phase::Hold { .. } => {}
            }
        }
        busy_reason(status)
    }

    /// Reason shown in the Tab Inspector when a retry or unclear-delivery hold
    /// blocks handover.
    pub(crate) fn block_reason(&self, tab_id: &str) -> Option<&'static str> {
        let q = self.tabs.get(tab_id)?;
        match q.phase {
            Phase::Retry {
                reason: RetryReason::SaveFailed,
                ..
            } => Some("Could not save queued message — retrying."),
            Phase::Retry {
                reason: RetryReason::Blocked,
                ..
            } => Some("Draft or prompt in input box — waiting to retry."),
            Phase::Retry {
                reason: RetryReason::ScrolledUp,
                ..
            } => Some("The tab is scrolled up — waiting to retry."),
            Phase::Hold {
                deadline, reason, ..
            } => Some(reason.label(deadline.is_some())),
            Phase::Ready
            | Phase::Saving(_)
            | Phase::HandingOver(_)
            | Phase::AwaitStart { .. }
            | Phase::Working => None,
        }
    }

    pub(crate) fn enqueue(&mut self, msg: QueuedMsg) -> Result<(), EnqueueError> {
        if msg.raw_message.len() > MAX_MESSAGE_BYTES {
            return Err(EnqueueError::TooLarge);
        }
        let q = self.tabs.entry(msg.tab_id.clone()).or_default();
        if q.reserved_len() >= MAX_QUEUED_PER_TAB {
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

    pub(crate) fn tab_ids(&self) -> Vec<String> {
        self.tabs.keys().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn phase_of(&self, tab_id: &str) -> Phase {
        self.tabs
            .get(tab_id)
            .map_or(Phase::Ready, |q| q.phase.clone())
    }

    #[cfg(test)]
    pub(crate) fn gap_timeouts_recorded(&self) -> u64 {
        self.gap_timeouts
    }

    #[cfg(test)]
    pub(crate) fn set_writer(&mut self, writer: QueueWriter) {
        self.writer = writer;
    }

    pub(crate) fn take_next_for_tab(&mut self, tab_id: &str) -> Option<QueuedMsg> {
        let q = self.tabs.get_mut(tab_id)?;
        let taken = q.messages.pop_front();
        if let Some(msg) = &taken {
            if q.retry_backoff.is_some_and(|(id, _)| id == msg.id) {
                q.retry_backoff = None;
            }
            if matches!(q.phase, Phase::Retry { .. }) {
                q.phase = Phase::Ready;
                q.retry_backoff = None;
            }
        }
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
        if q.retry_backoff.is_some_and(|(bid, _)| bid == removed.id) {
            q.retry_backoff = None;
        }
        if (pos == 0 || q.messages.is_empty()) && matches!(q.phase, Phase::Retry { .. }) {
            q.phase = Phase::Ready;
            q.retry_backoff = None;
        }
        if q.is_idle() {
            self.tabs.remove(&tab_id);
        }
        Ok(removed)
    }

    /// Runs one event through the pure [`step`] function for `tab_id`, updating
    /// `phase` and executing queue mutations (`PopFront`, `PushFront`,
    /// `FailTab`). Returns the remaining side effects for the window shell.
    ///
    /// Callers with a pre-read observation timestamp must use
    /// [`Self::apply_event_observed`]; this wrapper passes `observed_ns = 0` so
    /// an unknown read time never gets stamped with a fresh post-Enter `now_ns()`.
    pub(crate) fn apply_event(
        &mut self,
        tab_id: &str,
        event: StepEvent,
        state: TabState,
        now: Instant,
    ) -> Vec<StepEffect> {
        self.apply_event_observed(tab_id, event, state, 0, now)
    }

    pub(crate) fn apply_event_observed(
        &mut self,
        tab_id: &str,
        event: StepEvent,
        state: TabState,
        observed_ns: u64,
        now: Instant,
    ) -> Vec<StepEffect> {
        let Some(q) = self.tabs.get_mut(tab_id) else {
            return Vec::new();
        };
        let prev = std::mem::replace(&mut q.phase, Phase::Ready);
        let front = q.messages.front().cloned();
        let active_msg_id = match &prev {
            Phase::Saving(msg) | Phase::HandingOver(msg) => Some(msg.id),
            _ => front.as_ref().map(|m| m.id),
        };
        let prev_backoff = q
            .retry_backoff
            .filter(|(id, _)| active_msg_id == Some(*id))
            .map(|(_, delay)| delay);
        let is_delivered_event = matches!(event, StepEvent::Delivered { .. });
        let saw_busy_now =
            matches!(prev, Phase::HandingOver(_)) && is_busy(state.status) && !may_send(state);
        if saw_busy_now && observed_ns > 0 {
            q.last_busy_ns = q.last_busy_ns.max(observed_ns);
        }
        let enter_ns = q.active_handover.as_ref().map_or(0, |h| h.enter_sent_ns());
        let (mut next, effects) = step(prev, event, front.as_ref(), state, now);
        if is_delivered_event
            && matches!(next, Phase::AwaitStart { .. })
            && enter_ns > 0
            && q.last_busy_ns >= enter_ns
        {
            if is_idle(state.status) {
                next = Phase::Ready;
            } else if is_busy(state.status) {
                next = Phase::Working;
            }
        }
        if !matches!(next, Phase::HandingOver(_)) {
            q.active_handover = None;
            q.last_busy_ns = 0;
        }
        // Keep retry backoff across Retry -> BoxChecked(Empty) -> Saving ->
        // HandingOver -> Delivered(retryable) so the delay grows even when the
        // box check disagrees with delivery (#560).
        if is_delivered_event {
            if let Phase::Retry {
                at,
                reason: RetryReason::Blocked,
                delay,
            } = &mut next
            {
                if let Some(prev_delay) = prev_backoff {
                    *delay = prev_delay;
                    *at = now + prev_delay;
                }
            }
        }
        q.retry_backoff = match &next {
            Phase::Retry { delay, .. } => effects
                .iter()
                .find_map(|e| match e {
                    StepEffect::PushFront(msg) => Some((msg.id, *delay)),
                    _ => None,
                })
                .or_else(|| front.as_ref().map(|m| (m.id, *delay))),
            Phase::Saving(msg) | Phase::HandingOver(msg) => {
                q.retry_backoff.filter(|(id, _)| *id == msg.id)
            }
            Phase::Ready | Phase::AwaitStart { .. } | Phase::Working | Phase::Hold { .. } => None,
        };
        q.phase = next;
        let mut out = Vec::with_capacity(effects.len());
        let mut drained = Vec::new();
        for eff in effects {
            match eff {
                StepEffect::PopFront => {
                    q.messages.pop_front();
                }
                StepEffect::PushFront(msg) => {
                    if q.messages.len() >= MAX_QUEUED_PER_TAB {
                        out.push(StepEffect::FailMsg {
                            msg,
                            reason: EnqueueError::TooMany.message(),
                        });
                    } else {
                        q.messages.push_front(msg);
                    }
                }
                StepEffect::FailTab { reason } => {
                    drained = q.messages.drain(..).collect();
                    out.push(StepEffect::FailTab { reason });
                }
                StepEffect::LogGapTimeout => {
                    self.gap_timeouts += 1;
                    out.push(StepEffect::LogGapTimeout);
                }
                other => out.push(other),
            }
        }
        if q.is_idle() {
            self.tabs.remove(tab_id);
        }
        if !drained.is_empty() {
            // Convert FailTab marker into per-message FailMsg effects so callers
            // handle each drained message uniformly without keeping extra state.
            out.retain(|e| !matches!(e, StepEffect::FailTab { .. }));
            if let Some(reason) = out_fail_reason(front.as_ref(), state) {
                for msg in drained {
                    out.push(StepEffect::FailMsg { msg, reason });
                }
            }
        }
        out
    }

    /// Earliest instant any tab needs a timed wake-up, or `None` when no timer
    /// is needed. Derived purely from each tab's [`Phase`].
    pub(crate) fn next_wake_at(&self) -> Option<Instant> {
        self.tabs
            .values()
            .filter_map(|q| phase_next_wake(&q.phase))
            .min()
    }

    pub(crate) fn persisted_snapshot(&self, now: Instant) -> PersistedSnapshot {
        let mut queued = Vec::new();
        let mut in_flight = Vec::new();
        let mut gaps = Vec::new();
        let mut holds = Vec::new();
        for (tab_id, q) in &self.tabs {
            match &q.phase {
                // `Saving` holds the message in `in_flight` so coalesced writes
                // never drop the handover record before `Event::Saved` confirms.
                Phase::Saving(msg) | Phase::HandingOver(msg) => {
                    in_flight.push(msg.clone());
                }
                Phase::AwaitStart { deadline } => {
                    let remaining_ms =
                        u64::try_from(deadline.saturating_duration_since(now).as_millis())
                            .unwrap_or(u64::MAX);
                    gaps.push(PersistedGap {
                        tab_id: tab_id.clone(),
                        started: false,
                        remaining_ms,
                    });
                }
                Phase::Working => {
                    gaps.push(PersistedGap {
                        tab_id: tab_id.clone(),
                        started: true,
                        remaining_ms: 0,
                    });
                }
                Phase::Hold { deadline, reason } => {
                    let remaining_ms = deadline.map(|d| {
                        u64::try_from(d.saturating_duration_since(now).as_millis())
                            .unwrap_or(u64::MAX)
                    });
                    holds.push(PersistedHold {
                        tab_id: tab_id.clone(),
                        remaining_ms,
                        reason: *reason,
                    });
                }
                Phase::Ready | Phase::Retry { .. } => {}
            }
            queued.extend(q.messages.iter().cloned());
        }
        PersistedSnapshot {
            queued,
            in_flight,
            gaps,
            holds,
        }
    }

    /// Persist queued messages, in-flight messages, gaps, and holds synchronously
    /// within [`SAVE_TIMEOUT`] (atomic `0600` file). Never logs message content.
    pub(crate) fn save_for_restart(&self, dir: &Path) -> Result<(), String> {
        self.writer.enqueue_and_wait(
            dir.to_path_buf(),
            self.persisted_snapshot(Instant::now()),
            SAVE_TIMEOUT,
        )
    }

    /// Schedule a coalesced background write through the single monotonic writer.
    pub(crate) fn persist_async(&self, dir: PathBuf) -> Result<u64, String> {
        self.writer
            .enqueue(dir, self.persisted_snapshot(Instant::now()))
    }

    /// Wait up to [`SAVE_TIMEOUT`] for the latest scheduled write (quit/restart).
    pub(crate) fn flush_persist(&self) -> Result<(), String> {
        self.writer.flush_with_timeout(SAVE_TIMEOUT)
    }

    /// Read queued messages, in-flight messages (returned as `failed_unknown`),
    /// active start gaps, and holds after a window start/restart.
    ///
    /// Valid handoff files stay on disk until the next state write replaces or
    /// removes them, so a second quit never loses them. Symlinks, oversized
    /// files, and corrupt files are refused, deleted, and logged without content.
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
                    holds: Vec::new(),
                }
            }
        };

        let mut restored = Vec::with_capacity(snap.queued.len());
        let mut failed_rejected = Vec::new();
        for mut msg in snap.queued {
            if msg.formatted.is_empty() {
                msg.formatted =
                    format_message(&msg.from_label, msg.from_session_id, &msg.raw_message);
            }
            match self.enqueue(msg.clone()) {
                Ok(()) => restored.push(msg),
                Err(err) => failed_rejected.push((msg, err.message())),
            }
        }
        for gap in snap.gaps {
            let q = self.tabs.entry(gap.tab_id).or_default();
            q.phase = if gap.started {
                Phase::Working
            } else {
                Phase::AwaitStart {
                    deadline: now + Duration::from_millis(gap.remaining_ms),
                }
            };
        }
        for hold in snap.holds {
            let q = self.tabs.entry(hold.tab_id).or_default();
            q.phase = Phase::Hold {
                deadline: hold.remaining_ms.map(|ms| now + Duration::from_millis(ms)),
                reason: hold.reason,
            };
        }
        let mut failed_unknown = Vec::with_capacity(snap.in_flight.len());
        for mut msg in snap.in_flight {
            if msg.formatted.is_empty() {
                msg.formatted =
                    format_message(&msg.from_label, msg.from_session_id, &msg.raw_message);
            }
            let q = self.tabs.entry(msg.tab_id.clone()).or_default();
            if matches!(q.phase, Phase::Ready) {
                q.phase = Phase::AwaitStart {
                    deadline: now + START_GAP_LIMIT,
                };
            }
            failed_unknown.push(msg);
        }
        RestartLoad {
            queued: restored,
            failed_unknown,
            failed_rejected,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tabs.values().all(TabQueue::is_idle)
    }

    fn drain_events(&mut self) -> Vec<PendingEvent> {
        let Ok(mut events) = self.pending_events.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *events)
    }

    fn has_events(&self) -> bool {
        self.pending_events.lock().is_ok_and(|e| !e.is_empty())
    }
}

fn out_fail_reason(front: Option<&QueuedMsg>, state: TabState) -> Option<&'static str> {
    front.and_then(|msg| fail_reason(msg, state))
}

fn write_snapshot_atomic(dir: &Path, snap: &PersistedSnapshot, seq: u64) -> Result<(), String> {
    let target = dir.join(RESTART_FILE);
    if snap.queued.is_empty()
        && snap.in_flight.is_empty()
        && snap.gaps.is_empty()
        && snap.holds.is_empty()
    {
        return match std::fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("could not remove restart queue file: {err}")),
        };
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
    if let Err(err) = file.write_all(&body) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not write restart queue file: {err}"));
    }
    if let Err(err) = file.sync_all() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not sync restart queue file: {err}"));
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not commit restart queue file: {err}"));
    }
    Ok(())
}

pub(crate) fn queued_reply_json(msg: &QueuedMsg, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "id": msg.id,
        "session_id": msg.expected_live,
        "tab_id": msg.tab_id,
        "workspace": msg.workspace,
        "status": "queued",
        "reason": reason,
    })
}

pub(crate) fn taken_reply_json(
    msg: &QueuedMsg,
    to_session_id: Option<SessionId>,
) -> serde_json::Value {
    serde_json::json!({
        "id": msg.id,
        "session_id": to_session_id.or(msg.expected_live),
        "workspace": msg.workspace,
        "status": "taken",
        "reason": "the target tab took this message from its queue",
    })
}

pub(crate) fn withdrawn_reply_json(msg: &QueuedMsg) -> serde_json::Value {
    serde_json::json!({
        "id": msg.id,
        "session_id": msg.expected_live,
        "workspace": msg.workspace,
        "status": "withdrawn",
        "reason": "withdrawn by sender before delivery",
    })
}

fn failed_reply_json(
    msg: &QueuedMsg,
    session_id: Option<SessionId>,
    reason: &str,
    unknown: bool,
) -> serde_json::Value {
    let mut val = serde_json::json!({
        "id": msg.id,
        "session_id": session_id,
        "workspace": msg.workspace,
        "status": "failed",
        "reason": reason,
    });
    if unknown {
        val["outcome"] = serde_json::json!(Outcome::Unknown);
    }
    val
}

fn delivery_reply_json(answer: deliver::Answer, msg: &QueuedMsg) -> serde_json::Value {
    let mut val = crate::delivery(Ok(Some(answer)));
    if is_unclear_delivery(answer) {
        val["outcome"] = serde_json::json!(Outcome::Unknown);
    }
    val["id"] = msg.id.into();
    val["session_id"] = msg.expected_live.into();
    val["workspace"] = msg.workspace.clone().into();
    val
}

impl Rusterm {
    /// Whether `move_queued_messages` has work right now. Derived purely from
    /// pending worker events, delayed lock handoff, and [`phase_is_due`].
    pub(crate) fn msg_queue_is_due(&self, sessions: &Sessions) -> bool {
        if self.msg_queue.has_events()
            || self.msg_queue.has_pending_lock()
            || self
                .msg_queue
                .watch_results
                .lock()
                .is_ok_and(|r| !r.is_empty())
        {
            return true;
        }
        if self.wanted_watch_keys(sessions) != self.msg_queue.active_watch_keys {
            return true;
        }
        if self.msg_queue.is_empty() {
            return false;
        }
        let now = Instant::now();
        for (tab_id, q) in &self.msg_queue.tabs {
            let state = self.queue_tab_state(tab_id, sessions);
            if handover_needs_busy_mark(q, state)
                || phase_is_due(&q.phase, q.messages.front(), state, now)
            {
                return true;
            }
        }
        false
    }

    /// Captures the observation timestamp strictly BEFORE reading `state`, so
    /// an old `Running` observation can never receive a post-Enter timestamp.
    fn queue_tab_state_observed(&self, tab_id: &str, sessions: &Sessions) -> (TabState, u64) {
        let observed_ns = crate::turn_over::now_ns().max(1);
        (self.queue_tab_state(tab_id, sessions), observed_ns)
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
                turn_over: false,
            };
        };
        let tab = self.tab_at(place);
        let live = tab.live.and_then(|id| sessions.live(id));
        let exited = tab.exit.is_some() || live.as_ref().is_some_and(|l| l.exit().is_some());
        let turn_over = self.tab_turn_over_now(tab_id, tab, sessions);
        TabState {
            exists: true,
            program: tab.program,
            reported: tab.reported,
            status: tab.status,
            exited,
            live: tab.live,
            turn_over,
        }
    }

    /// Acquires the exclusive queue lock in `dir`, loads the restart snapshot,
    /// and immediately arms any timer required by restored `AwaitStart` or
    /// `Hold` phases. Without the lock the window neither reads nor writes the
    /// file and keeps its queue purely in memory.
    #[cfg(test)]
    pub(crate) fn start_msg_queue_from_disk(&mut self, dir: &Path, now: Instant) -> RestartLoad {
        self.start_msg_queue_from_disk_wait(dir, false, now)
    }

    /// Same as [`Self::start_msg_queue_from_disk`], optionally waiting up to
    /// [`LOCK_WAIT_LIMIT`] off the drawing thread after "Restart Rusterm".
    pub(crate) fn start_msg_queue_from_disk_wait(
        &mut self,
        dir: &Path,
        wait_for_lock: bool,
        now: Instant,
    ) -> RestartLoad {
        // Leave the folder untouched when no saved queue exists; the lock is
        // taken lazily when the first message is saved.
        if std::fs::symlink_metadata(dir.join(RESTART_FILE)).is_err() {
            self.msg_queue.store = StoreOwner {
                candidate_dir: Some(dir.to_path_buf()),
                dir: None,
                _lock: None,
            };
            return RestartLoad::default();
        }
        match try_acquire_store_lock(dir) {
            Ok(Some(lock)) => {
                self.msg_queue.store = StoreOwner {
                    candidate_dir: Some(dir.to_path_buf()),
                    dir: Some(dir.to_path_buf()),
                    _lock: Some(lock),
                };
                let loaded = self.msg_queue.load_snapshot_after_restart(dir, now);
                self.schedule_queue_wake(now);
                loaded
            }
            Ok(None) if wait_for_lock => {
                let pending_lock = Arc::clone(&self.msg_queue.pending_lock);
                let tx = self.starts.tx.clone();
                let dir_owned = dir.to_path_buf();
                let _ = std::thread::Builder::new()
                    .name("msg-queue-lock".into())
                    .spawn(move || {
                        let deadline = Instant::now() + LOCK_WAIT_LIMIT;
                        loop {
                            match try_acquire_store_lock(&dir_owned) {
                                Ok(Some(lock)) => {
                                    if let Ok(mut slot) = pending_lock.lock() {
                                        *slot = Some(PendingStoreLock {
                                            dir: dir_owned,
                                            lock,
                                        });
                                    }
                                    if let Some(tx) = tx {
                                        tx.send(Told::TextsAreLate);
                                    }
                                    return;
                                }
                                Ok(None) => {
                                    if Instant::now() >= deadline {
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(25));
                                }
                                Err(err) => {
                                    eprintln!("{CLI}: {err}");
                                    return;
                                }
                            }
                        }
                    });
                RestartLoad::default()
            }
            Ok(None) => RestartLoad::default(),
            Err(err) => {
                eprintln!("{CLI}: {err}");
                RestartLoad::default()
            }
        }
    }

    fn tab_claude_sessions_dir(&self, tab_id: &str) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(dir) = &self.msg_queue.sessions_dir_override {
            return Some(dir.clone());
        }
        let (p, _, _) = self.place_of(tab_id)?;
        let binding = self.profiles.get(p)?.profile.binding();
        binding.directory().map(|dir| dir.join("sessions"))
    }

    fn turn_over_dir(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(dir) = &self.msg_queue.turn_over_dir_override {
            return Some(dir.clone());
        }
        crate::turn_over::default_dir()
    }

    fn wanted_watch_keys(&self, sessions: &Sessions) -> Vec<(String, SessionId, Program)> {
        let mut keys = Vec::new();
        for (tab_id, q) in &self.msg_queue.tabs {
            if !q.has_pending_work() {
                continue;
            }
            let Some(place) = self.place_of(tab_id) else {
                continue;
            };
            let tab = self.tab_at(place);
            if tab.status != Status::Running
                || !matches!(tab.program, Program::Claude | Program::Agy)
                || !tab.reported
            {
                continue;
            }
            let Some(session_id) = tab.live else {
                continue;
            };
            if sessions.live(session_id).is_none() {
                continue;
            }
            keys.push((tab_id.clone(), session_id, tab.program));
        }
        keys.sort_by(|a, b| a.0.cmp(&b.0));
        keys
    }

    fn tab_turn_over_now(&self, tab_id: &str, tab: &crate::Session, sessions: &Sessions) -> bool {
        if tab.status != Status::Running || !matches!(tab.program, Program::Claude | Program::Agy) {
            return false;
        }
        let Some(confirmed) = self.msg_queue.turn_over_cache.get(tab_id) else {
            return false;
        };
        let Some(live) = tab.live.and_then(|id| sessions.live(id)) else {
            return false;
        };
        let marks = live.transport().turn_marks();
        let t = confirmed.over.t;
        t > marks.last_enter_ns()
            && t > marks.last_subtasks_change_ns()
            && t > marks.last_idle_or_done_ns()
    }

    fn drain_turn_over_results(&mut self) {
        let results = self
            .msg_queue
            .watch_results
            .lock()
            .map(|mut r| std::mem::take(&mut *r))
            .unwrap_or_default();
        for (tab_id, watch_gen, confirmed) in results {
            if self.msg_queue.watch_gens.get(&tab_id) != Some(&watch_gen) {
                continue;
            }
            match confirmed {
                Some(c) => {
                    self.msg_queue.turn_over_cache.insert(tab_id, c);
                }
                None => {
                    self.msg_queue.turn_over_cache.remove(&tab_id);
                }
            }
        }
    }

    fn sync_turn_over_watcher(&mut self, sessions: &Sessions) {
        let keys = self.wanted_watch_keys(sessions);
        let turn_over_dir = self.turn_over_dir();
        let mut targets = Vec::new();
        for (tab_id, session_id, program) in &keys {
            let Some(live) = sessions.live(*session_id) else {
                continue;
            };
            let watch_gen = match self.msg_queue.watch_gens.get(tab_id) {
                Some(&g) => g,
                None => {
                    self.msg_queue.turn_over_gen = self.msg_queue.turn_over_gen.wrapping_add(1);
                    let g = self.msg_queue.turn_over_gen;
                    self.msg_queue.watch_gens.insert(tab_id.clone(), g);
                    g
                }
            };
            targets.push(WatchTarget {
                tab_id: tab_id.clone(),
                session_id: *session_id,
                program: *program,
                watch_gen,
                sessions_dir: self.tab_claude_sessions_dir(tab_id),
                turn_over_dir: turn_over_dir.clone(),
                transport: Arc::clone(live.transport()),
            });
        }
        // Drop cached entries and generations for tabs no longer waiting/running.
        self.msg_queue
            .turn_over_cache
            .retain(|id, _| targets.iter().any(|t| &t.tab_id == id));
        self.msg_queue
            .watch_gens
            .retain(|id, _| targets.iter().any(|t| &t.tab_id == id));
        self.msg_queue.active_watch_keys = keys;
        let should_spawn = {
            let Ok(mut state) = self.msg_queue.watch_state.lock() else {
                return;
            };
            state.targets = targets;
            if state.targets.is_empty() || state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let watch_state = Arc::clone(&self.msg_queue.watch_state);
        let watch_results = Arc::clone(&self.msg_queue.watch_results);
        #[cfg(test)]
        let exit_gate = Arc::clone(&self.msg_queue.watch_exit_gate);
        let tx = self.starts.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("msg-queue-turn-watch".into())
            .spawn(move || {
                struct ResetOnPanic(Arc<Mutex<WatchState>>, bool);
                impl Drop for ResetOnPanic {
                    fn drop(&mut self) {
                        if !self.1 {
                            if let Ok(mut state) = self.0.lock() {
                                state.running = false;
                            }
                        }
                    }
                }
                let mut reset = ResetOnPanic(Arc::clone(&watch_state), false);
                let mut last: HashMap<String, (u64, Option<crate::turn_over::Confirmed>)> =
                    HashMap::new();
                loop {
                    #[cfg(test)]
                    let is_empty = watch_state
                        .lock()
                        .map(|state| state.targets.is_empty())
                        .unwrap_or(true);
                    #[cfg(test)]
                    if is_empty {
                        if let Some(gate) = exit_gate.lock().ok().and_then(|mut g| g.take()) {
                            gate();
                        }
                    }
                    let snapshot_targets: Vec<WatchTarget> = {
                        let Ok(mut state) = watch_state.lock() else {
                            return;
                        };
                        if state.targets.is_empty() {
                            state.running = false;
                            reset.1 = true;
                            return;
                        }
                        state.targets.clone()
                    };
                    last.retain(|id, _| snapshot_targets.iter().any(|t| &t.tab_id == id));
                    let mut changed = false;
                    for target in snapshot_targets {
                        let found = target.turn_over_dir.as_deref().and_then(|dir| {
                            let (_exit, Some(status)) = target.transport.program_status() else {
                                return None;
                            };
                            if status.state != State::Working {
                                return None;
                            }
                            let screen = target.transport.fresh_snapshot().ok()?;
                            let env = crate::turn_over::LiveProcEnv::snapshot(
                                target.transport.pid(),
                                target.sessions_dir,
                            );
                            let marks = target.transport.turn_marks();
                            crate::turn_over::evaluate(
                                dir,
                                target.session_id,
                                target.program,
                                &status,
                                &marks,
                                &screen,
                                &env,
                                crate::turn_over::now_ns(),
                            )
                        });
                        if last.get(&target.tab_id) != Some(&(target.watch_gen, found.clone())) {
                            last.insert(target.tab_id.clone(), (target.watch_gen, found.clone()));
                            if let Ok(mut out) = watch_results.lock() {
                                out.push((target.tab_id, target.watch_gen, found));
                            }
                            changed = true;
                        }
                    }
                    if changed {
                        if let Some(tx) = &tx {
                            tx.send(Told::TextsAreLate);
                        }
                    }
                    std::thread::sleep(crate::turn_over::POLL_INTERVAL);
                }
            });
        if spawned.is_err() {
            if let Ok(mut state) = self.msg_queue.watch_state.lock() {
                state.running = false;
            }
        }
    }

    pub(crate) fn move_queued_messages(&mut self, sessions: &Sessions) {
        let now = Instant::now();
        let mut persist_needed = false;
        self.drain_turn_over_results();

        // 0. Finish delayed lock acquisition after "Restart Rusterm".
        if let Some(pending) = self.msg_queue.take_pending_lock() {
            let had_memory_msgs = !self.msg_queue.is_empty();
            self.msg_queue.store = StoreOwner {
                candidate_dir: Some(pending.dir.clone()),
                dir: Some(pending.dir.clone()),
                _lock: Some(pending.lock),
            };
            let loaded = self
                .msg_queue
                .load_snapshot_after_restart(&pending.dir, now);
            if !loaded.queued.is_empty()
                || !loaded.failed_unknown.is_empty()
                || !loaded.failed_rejected.is_empty()
            {
                crate::restore_msg_history_snapshot(loaded);
            }
            if had_memory_msgs {
                persist_needed = true;
            }
        }

        // 1. Apply completed background events (Saved / Delivered / BoxChecked).
        for pending in self.msg_queue.drain_events() {
            let (state, observed_ns) = self.queue_tab_state_observed(&pending.tab_id, sessions);
            let was_retry = self
                .msg_queue
                .tabs
                .get(&pending.tab_id)
                .is_some_and(|q| matches!(q.phase, Phase::Retry { .. }));
            let blocked_box_check = matches!(
                pending.event,
                StepEvent::BoxChecked { result } if result != BoxCheck::Empty
            );
            let prev_tag = self
                .msg_queue
                .tabs
                .get(&pending.tab_id)
                .map(|q| phase_persist_key(&q.phase, q.messages.len()));
            let effects = self.msg_queue.apply_event_observed(
                &pending.tab_id,
                pending.event,
                state,
                observed_ns,
                now,
            );
            let next_tag = self
                .msg_queue
                .tabs
                .get(&pending.tab_id)
                .map(|q| phase_persist_key(&q.phase, q.messages.len()));
            if should_persist_step(prev_tag, next_tag, &effects) {
                persist_needed = true;
            }
            if was_retry && blocked_box_check {
                if let Some(reason) = pending.reason.as_deref() {
                    if let Some(front_id) = self
                        .msg_queue
                        .tabs
                        .get(&pending.tab_id)
                        .and_then(|q| q.messages.front())
                        .map(|m| m.id)
                    {
                        settle_message_status(front_id, state.live, "queued", Some(reason));
                    }
                }
            }
            self.execute_queue_effects(&pending.tab_id, effects, state, sessions, now);
        }

        // 2. Drive due tick transitions (bounded loop handles e.g. Working -> Ready -> Saving).
        let tab_ids = self.msg_queue.tab_ids();
        for tab_id in tab_ids {
            for _ in 0..3 {
                let (state, observed_ns) = self.queue_tab_state_observed(&tab_id, sessions);
                if let Some(q) = self.msg_queue.tabs.get_mut(&tab_id) {
                    if handover_needs_busy_mark(q, state) {
                        q.last_busy_ns = q.last_busy_ns.max(observed_ns);
                    }
                }
                let due = self
                    .msg_queue
                    .tabs
                    .get(&tab_id)
                    .is_some_and(|q| phase_is_due(&q.phase, q.messages.front(), state, now));
                if !due {
                    break;
                }
                let was_retry = self
                    .msg_queue
                    .tabs
                    .get(&tab_id)
                    .is_some_and(|q| matches!(q.phase, Phase::Retry { .. }));
                let prev_tag = self
                    .msg_queue
                    .tabs
                    .get(&tab_id)
                    .map(|q| phase_persist_key(&q.phase, q.messages.len()));
                let effects = self.msg_queue.apply_event_observed(
                    &tab_id,
                    StepEvent::Tick,
                    state,
                    observed_ns,
                    now,
                );
                let next_tag = self
                    .msg_queue
                    .tabs
                    .get(&tab_id)
                    .map(|q| phase_persist_key(&q.phase, q.messages.len()));
                if should_persist_step(prev_tag, next_tag, &effects) {
                    persist_needed = true;
                }
                if was_retry
                    && !may_send(state)
                    && self
                        .msg_queue
                        .tabs
                        .get(&tab_id)
                        .is_some_and(|q| matches!(q.phase, Phase::Ready))
                {
                    if let Some(front_id) = self
                        .msg_queue
                        .tabs
                        .get(&tab_id)
                        .and_then(|q| q.messages.front())
                        .map(|m| m.id)
                    {
                        settle_message_status(front_id, state.live, "queued", None);
                    }
                }
                self.execute_queue_effects(&tab_id, effects, state, sessions, now);
            }
        }

        if persist_needed {
            if let Some(dir) = self.msg_queue.ensure_store_dir() {
                let _ = self.msg_queue.persist_async(dir);
            }
        }
        self.sync_turn_over_watcher(sessions);
        self.schedule_queue_wake(now);
    }

    fn execute_queue_effects(
        &mut self,
        tab_id: &str,
        effects: Vec<StepEffect>,
        state: TabState,
        sessions: &Sessions,
        now: Instant,
    ) {
        for effect in effects {
            match effect {
                StepEffect::PopFront | StepEffect::PushFront(_) | StepEffect::FailTab { .. } => {}
                StepEffect::LogGapTimeout => {
                    eprintln!(
                        "{CLI}: queued message start-gap timed out for tab {tab_id}; continuing"
                    );
                }
                StepEffect::FailMsg { msg, reason } => {
                    settle_message_status(msg.id, state.live, "failed", Some(reason));
                    if let Some(ref reply) = msg.direct_reply {
                        reply.send_once(failed_reply_json(&msg, state.live, reason, false));
                    }
                }
                StepEffect::SettleDelivered {
                    msg,
                    to_session_id,
                    reply_json,
                } => {
                    if let Some(id) = to_session_id {
                        crate::ask::window::clear_stopped(self, id);
                    }
                    self.msg_queue.turn_over_cache.remove(tab_id);
                    self.msg_queue.watch_gens.remove(tab_id);
                    settle_message_status(msg.id, to_session_id, "delivered", None);
                    if let Some(reply) = msg.direct_reply {
                        reply.send_once(reply_json);
                    }
                }
                StepEffect::SettleUnknown {
                    msg,
                    to_session_id,
                    reason,
                    reply_json,
                } => {
                    self.msg_queue.turn_over_cache.remove(tab_id);
                    self.msg_queue.watch_gens.remove(tab_id);
                    crate::settle_message_outcome(
                        msg.id,
                        to_session_id,
                        "failed",
                        Some(&reason),
                        true,
                    );
                    if let Some(reply) = msg.direct_reply {
                        let mut reply_json = reply_json;
                        reply_json["outcome"] = serde_json::json!(Outcome::Unknown);
                        reply.send_once(reply_json);
                    }
                }
                StepEffect::SettleFailed {
                    msg,
                    to_session_id,
                    reason,
                    reply_json,
                } => {
                    settle_message_status(msg.id, to_session_id, "failed", reason.as_deref());
                    if let Some(reply) = msg.direct_reply {
                        reply.send_once(reply_json);
                    }
                }
                StepEffect::ReplyQueued { msg, reason } => {
                    // When `Saving -> Ready` happened because the agent started
                    // working, reply "busy" to a waiting sender but clear any
                    // stale obstacle reason from `msg history`.
                    let still_retrying = self
                        .msg_queue
                        .tabs
                        .get(tab_id)
                        .is_some_and(|q| !matches!(q.phase, Phase::Ready));
                    let history_reason = still_retrying.then_some(reason.as_str());
                    settle_message_status(msg.id, state.live, "queued", history_reason);
                    if let Some(ref reply) = msg.direct_reply {
                        reply.send_once(queued_reply_json(&msg, &reason));
                    }
                }
                StepEffect::SaveForHandover(msg) => {
                    self.spawn_save_for_handover(msg, state, sessions, now);
                }
                StepEffect::StartDelivery(msg) => {
                    self.spawn_queued_delivery(msg, state, sessions, now);
                }
                StepEffect::CheckBox => {
                    self.spawn_box_check(tab_id, state, sessions, now);
                }
            }
        }
    }

    fn spawn_save_for_handover(
        &mut self,
        msg: QueuedMsg,
        state: TabState,
        sessions: &Sessions,
        now: Instant,
    ) {
        let Some(dir) = self.msg_queue.ensure_store_dir() else {
            // In-memory-only window (no saved layout file or another window holds
            // the lock): proceed without reading or writing disk.
            let event = StepEvent::Saved {
                msg_id: msg.id,
                result: Ok(()),
            };
            let next = self.msg_queue.apply_event(&msg.tab_id, event, state, now);
            self.execute_queue_effects(&msg.tab_id, next, state, sessions, now);
            return;
        };
        let snap = self.msg_queue.persisted_snapshot(now);
        let seq = match self.msg_queue.writer.enqueue(dir, snap) {
            Ok(seq) => seq,
            Err(err) => {
                let event = StepEvent::Saved {
                    msg_id: msg.id,
                    result: Err(err),
                };
                let next = self.msg_queue.apply_event(&msg.tab_id, event, state, now);
                self.execute_queue_effects(&msg.tab_id, next, state, sessions, now);
                return;
            }
        };
        let writer = self.msg_queue.writer.clone();
        let pending_events = Arc::clone(&self.msg_queue.pending_events);
        let tx = self.starts.tx.clone();
        let tab_id = msg.tab_id.clone();
        let msg_id = msg.id;
        let spawned = std::thread::Builder::new()
            .name("msg-queue-save".into())
            .spawn(move || {
                let result = writer.wait_for(seq, SAVE_TIMEOUT);
                if let Ok(mut list) = pending_events.lock() {
                    list.push(PendingEvent {
                        tab_id,
                        event: StepEvent::Saved { msg_id, result },
                        reason: None,
                    });
                }
                if let Some(tx) = tx {
                    tx.send(Told::TextsAreLate);
                }
            });
        if let Err(err) = spawned {
            let event = StepEvent::Saved {
                msg_id: msg.id,
                result: Err(format!("cannot start save thread: {err}")),
            };
            let next = self.msg_queue.apply_event(&msg.tab_id, event, state, now);
            self.execute_queue_effects(&msg.tab_id, next, state, sessions, now);
        }
    }

    fn spawn_queued_delivery(
        &mut self,
        msg: QueuedMsg,
        state: TabState,
        sessions: &Sessions,
        now: Instant,
    ) {
        let Some(live_id) = state.live else {
            let reason = "the tab has no terminal".to_owned();
            let reply_json = failed_reply_json(&msg, None, &reason, false);
            let event = StepEvent::Delivered {
                msg_id: msg.id,
                delivered: false,
                retryable: false,
                unclear: false,
                reason: Some(reason),
                to_session_id: None,
                reply_json,
            };
            let next = self.msg_queue.apply_event(&msg.tab_id, event, state, now);
            self.execute_queue_effects(&msg.tab_id, next, state, sessions, now);
            return;
        };
        let Some(live) = sessions.live(live_id) else {
            let reason = "the tab has no terminal".to_owned();
            let reply_json = failed_reply_json(&msg, Some(live_id), &reason, false);
            let event = StepEvent::Delivered {
                msg_id: msg.id,
                delivered: false,
                retryable: false,
                unclear: false,
                reason: Some(reason),
                to_session_id: Some(live_id),
                reply_json,
            };
            let next = self.msg_queue.apply_event(&msg.tab_id, event, state, now);
            self.execute_queue_effects(&msg.tab_id, next, state, sessions, now);
            return;
        };
        let to = Arc::clone(live.transport());
        let pending_events = Arc::clone(&self.msg_queue.pending_events);
        let tx = self.starts.tx.clone();
        let tab_id = msg.tab_id.clone();
        // Rule 2: fix the recipient before the first look. Only shell tabs use
        // `For::Anyone`; agent messages can never fall back to a shell command.
        let whom = match msg.expected_program {
            ProgramKind::Claude => For::Claude,
            ProgramKind::Agy => For::Agent(Program::Agy),
            ProgramKind::Codex => For::Agent(Program::Codex),
            ProgramKind::Shell => For::Anyone,
        };
        let msg_for_reply = msg.clone();
        let msg_id = msg.id;
        let turn_over_expected = (state.status == Status::Running && state.turn_over)
            .then(|| self.msg_queue.turn_over_cache.get(&msg.tab_id).cloned())
            .flatten();
        let sessions_dir = self.tab_claude_sessions_dir(&msg.tab_id);
        let turn_over_dir = self.turn_over_dir();
        let program = state.program;
        let marks = to.turn_marks();
        let handover = match turn_over_expected.clone() {
            Some(expected) => deliver::Handover::new_background(
                live_id,
                program,
                expected,
                turn_over_dir.clone(),
                sessions_dir.clone(),
                to.pid(),
                marks,
            ),
            None => deliver::Handover::new_normal(marks),
        };
        if whom != For::Anyone {
            if let Some(proc_id) = deliver::agent::front_process(to.pid()) {
                handover.fix_recipient(proc_id);
            }
        }
        if let Some(q) = self.msg_queue.tabs.get_mut(&msg.tab_id) {
            q.active_handover = Some(Arc::clone(&handover));
            q.last_busy_ns = 0;
        }
        let message = Message {
            text: msg.formatted.clone(),
            paste: false,
            call: control::Call::default(),
            came: Instant::now(),
            whom,
            met: deliver::Met::default(),
            guard: deliver::TurnGuard::from_handover(Arc::clone(&handover)),
        };
        let spawned = std::thread::Builder::new()
            .name("msg-queue-deliver".into())
            .spawn(move || {
                let check_turn_over = || -> Option<crate::turn_over::Confirmed> {
                    let dir = turn_over_dir.as_deref()?;
                    let (_exit, Some(status)) = to.program_status() else {
                        return None;
                    };
                    let screen = to.fresh_snapshot().ok()?;
                    let env =
                        crate::turn_over::LiveProcEnv::snapshot(to.pid(), sessions_dir.clone());
                    let marks = to.turn_marks();
                    crate::turn_over::evaluate(
                        dir,
                        live_id,
                        program,
                        &status,
                        &marks,
                        &screen,
                        &env,
                        crate::turn_over::now_ns(),
                    )
                };
                if let Some(expected) = &turn_over_expected {
                    // Check box before waiting 250 ms so draft/stash/scrolled-up
                    // retry immediately without pointless delay.
                    let now_check = Instant::now();
                    let box_block = match to.fresh_snapshot() {
                        Ok(screen) => {
                            let keys = to.last_keys();
                            let (check, reason) =
                                check_box_state(program, &screen, &keys, now_check, now_check);
                            (check != BoxCheck::Empty)
                                .then(|| reason.unwrap_or("the input box is busy"))
                        }
                        Err(_) => Some(deliver::Why::NoBox.queued_text()),
                    };
                    if let Some(reason) = box_block {
                        if let Ok(mut list) = pending_events.lock() {
                            list.push(PendingEvent {
                                tab_id,
                                event: StepEvent::Delivered {
                                    msg_id,
                                    delivered: false,
                                    retryable: true,
                                    unclear: false,
                                    reason: Some(reason.to_owned()),
                                    to_session_id: Some(live_id),
                                    reply_json: queued_reply_json(&msg_for_reply, reason),
                                },
                                reason: None,
                            });
                        }
                        if let Some(tx) = tx {
                            tx.send(Told::TextsAreLate);
                        }
                        return;
                    }
                    // Run the 250 ms confirmation outside the input queue so
                    // user keys are not held back during the gap.
                    let confirmed =
                        crate::turn_over::confirm_twice(crate::turn_over::CONFIRM_GAP, || {
                            check_turn_over().filter(|c| c == expected)
                        });
                    if confirmed.is_none() {
                        if let Ok(mut list) = pending_events.lock() {
                            list.push(PendingEvent {
                                tab_id,
                                event: StepEvent::Delivered {
                                    msg_id,
                                    delivered: false,
                                    retryable: true,
                                    unclear: false,
                                    reason: Some("the agent is working".to_owned()),
                                    to_session_id: Some(live_id),
                                    reply_json: queued_reply_json(
                                        &msg_for_reply,
                                        "the agent is working",
                                    ),
                                },
                                reason: None,
                            });
                        }
                        if let Some(tx) = tx {
                            tx.send(Told::TextsAreLate);
                        }
                        return;
                    }
                }
                let overall_end = Instant::now() + DELIVERY_WINDOW;
                let mut stopped_state: Option<State> = None;
                let outcome = deliver::deliver_until_if(&*to, &message, overall_end, || {
                    match to.program_status() {
                        (_exit, None) => {
                            if turn_over_expected.is_some() {
                                stopped_state = None;
                                return true;
                            }
                        }
                        (_exit, Some(status)) => {
                            if status.state == State::Blocked
                                || (status.state == State::Error && turn_over_expected.is_some())
                            {
                                stopped_state = Some(status.state);
                                return true;
                            }
                            if status.state == State::Working {
                                let still_over = turn_over_expected
                                    .as_ref()
                                    .is_some_and(|exp| check_turn_over().as_ref() == Some(exp));
                                if !still_over {
                                    stopped_state = Some(status.state);
                                    return true;
                                }
                            }
                        }
                    }
                    false
                });
                let (delivered, retryable, unclear, reason, reply_json) = match outcome {
                    DeliverOr::Stopped => {
                        let reason = match stopped_state {
                            Some(State::Blocked) => {
                                "the program waits for an answer of the user".to_owned()
                            }
                            _ => "the agent is working".to_owned(),
                        };
                        (
                            false,
                            true,
                            false,
                            Some(reason.clone()),
                            queued_reply_json(&msg_for_reply, &reason),
                        )
                    }
                    DeliverOr::Answer(answer) => {
                        let delivered = matches!(answer, deliver::Answer::Sent(_));
                        let unclear = !delivered && is_unclear_delivery(answer);
                        let retryable = !delivered && !unclear && is_retryable_delivery(answer);
                        let reason = if retryable {
                            answer.queued_reason()
                        } else {
                            answer.reason()
                        };
                        let reply_json = delivery_reply_json(answer, &msg_for_reply);
                        (delivered, retryable, unclear, reason, reply_json)
                    }
                };
                if let Ok(mut list) = pending_events.lock() {
                    list.push(PendingEvent {
                        tab_id,
                        event: StepEvent::Delivered {
                            msg_id,
                            delivered,
                            retryable,
                            unclear,
                            reason,
                            to_session_id: Some(live_id),
                            reply_json,
                        },
                        reason: None,
                    });
                }
                if let Some(tx) = tx {
                    tx.send(Told::TextsAreLate);
                }
            });
        if let Err(err) = spawned {
            let reason = format!("cannot start a thread: {err}");
            let reply_json = failed_reply_json(&msg, Some(live_id), &reason, false);
            let event = StepEvent::Delivered {
                msg_id: msg.id,
                delivered: false,
                retryable: false,
                unclear: false,
                reason: Some(reason),
                to_session_id: Some(live_id),
                reply_json,
            };
            let next = self.msg_queue.apply_event(&msg.tab_id, event, state, now);
            self.execute_queue_effects(&msg.tab_id, next, state, sessions, now);
        }
    }

    fn spawn_box_check(
        &mut self,
        tab_id: &str,
        state: TabState,
        sessions: &Sessions,
        now: Instant,
    ) {
        let Some(live_id) = state.live else {
            let event = StepEvent::BoxChecked {
                result: BoxCheck::Unreadable,
            };
            let next = self.msg_queue.apply_event(tab_id, event, state, now);
            self.execute_queue_effects(tab_id, next, state, sessions, now);
            return;
        };
        let Some(live) = sessions.live(live_id) else {
            let event = StepEvent::BoxChecked {
                result: BoxCheck::Unreadable,
            };
            let next = self.msg_queue.apply_event(tab_id, event, state, now);
            self.execute_queue_effects(tab_id, next, state, sessions, now);
            return;
        };
        let to = Arc::clone(live.transport());
        let pending_events = Arc::clone(&self.msg_queue.pending_events);
        let tx = self.starts.tx.clone();
        let tab_id_owned = tab_id.to_owned();
        let program = state.program;
        let spawned = std::thread::Builder::new()
            .name("msg-queue-box".into())
            .spawn(move || {
                let (result, reason) = check_box_from_transport(program, &*to);
                if let Ok(mut list) = pending_events.lock() {
                    list.push(PendingEvent {
                        tab_id: tab_id_owned,
                        event: StepEvent::BoxChecked { result },
                        reason: reason.map(str::to_owned),
                    });
                }
                if let Some(tx) = tx {
                    tx.send(Told::TextsAreLate);
                }
            });
        if spawned.is_err() {
            let event = StepEvent::BoxChecked {
                result: BoxCheck::Unreadable,
            };
            let next = self.msg_queue.apply_event(tab_id, event, state, now);
            self.execute_queue_effects(tab_id, next, state, sessions, now);
        }
    }

    fn schedule_queue_wake(&mut self, now: Instant) {
        let Some(wake_at) = self.msg_queue.next_wake_at() else {
            self.msg_queue.timer_for = None;
            return;
        };
        if wake_at <= now {
            self.msg_queue.timer_for = None;
            return;
        }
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
        if std::thread::Builder::new()
            .name("msg-queue-timer".into())
            .spawn(move || {
                std::thread::sleep(delay);
                tx.send(Told::TextsAreLate);
            })
            .is_err()
        {
            self.msg_queue.timer_for = None;
        }
    }
}

#[cfg(test)]
#[path = "msg_queue_tests.rs"]
mod tests;
