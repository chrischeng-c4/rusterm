//! Per-tab FIFO message queue for busy/waiting agent tabs (#510, Part 1).
//!
//! Keeps messages queued while an agent reports `Running` or `Waiting` and
//! hands them over one by one via the existing `src/deliver.rs` path. No
//! background timer runs while all queues are empty.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::live::SessionId;
use crate::{Program, Status};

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

#[derive(Default)]
pub(crate) struct MsgQueue {
    tabs: HashMap<String, TabQueue>,
}

impl MsgQueue {
    pub(crate) fn should_queue(
        &self,
        _tab_id: &str,
        _program: Program,
        _reported: bool,
        _status: Status,
    ) -> bool {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn enqueue(&mut self, _msg: QueuedMsg) -> Result<(), EnqueueError> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn list_for_tab(&self, _tab_id: &str) -> Vec<&QueuedMsg> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn take_next_for_tab(&mut self, _tab_id: &str) -> Option<QueuedMsg> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn withdraw(
        &mut self,
        _id: u64,
        _caller_session_id: Option<SessionId>,
    ) -> Result<QueuedMsg, WithdrawError> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn observe_status(
        &mut self,
        _tab_id: &str,
        _status: Status,
        _now: Instant,
    ) -> Option<GapOutcome> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn next_action(
        &mut self,
        _tab_id: &str,
        _state: TabState,
        _now: Instant,
    ) -> QueueAction {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn finish_delivery(
        &mut self,
        _tab_id: &str,
        _delivered: bool,
        _retryable: bool,
        _now: Instant,
        _gap_limit: Duration,
        _retry_delay: Duration,
    ) {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn next_wake_at(&self) -> Option<Instant> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn save_for_restart(&self, _dir: &Path) -> Result<(), String> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn load_after_restart(&mut self, _dir: &Path) -> Vec<QueuedMsg> {
        todo!("implemented after tests are committed")
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tabs
            .values()
            .all(|q| q.messages.is_empty() && q.in_flight.is_none() && q.awaiting_start.is_none())
    }
}

#[cfg(test)]
#[path = "msg_queue_tests.rs"]
mod tests;
