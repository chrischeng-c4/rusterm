//! Turn-boundary signs for handing a queued message over when only allowed
//! background work remains after an agent turn (#567; `docs/message-queue.md`,
//! `docs/start-hook.md`).

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::terminal::{ProgramStatus, Snapshot, State};
use crate::Program;

/// Private directory (`0700`) below the channel data directory.
pub(crate) const DIR: &str = "turn-over";
/// Claude Code `background_tasks[].type` values allowed for handover after `Stop`.
/// Try 3 adds `"monitor"`. Subagents intentionally wait in 0.10.0 (no second sign).
pub(crate) const CLAUDE_ALLOWED_KINDS: &[&str] = &["shell"];
/// `agy` footer background kinds allowed for handover after `Stop(fullyIdle: false)`.
/// Try 4 adds `"subagent"`.
pub(crate) const AGY_ALLOWED_KINDS: &[&str] = &["task"];
/// Rule 3: minimum age of an `.over` record before it counts.
pub(crate) const MIN_AGE: Duration = Duration::from_secs(1);
/// Rule 7: wait between the two confirming looks directly before delivery.
pub(crate) const CONFIRM_GAP: Duration = Duration::from_millis(250);
/// Watcher interval while at least one message waits on a `Running` tab.
#[allow(dead_code)]
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum bytes read from stdin in `turn-hook`.
#[allow(dead_code)]
pub(crate) const INPUT_LIMIT: u64 = 1024 * 1024;
/// Maximum bytes read from a `.start` or `.over` sign file.
#[allow(dead_code)]
pub(crate) const SIGN_FILE_LIMIT: u64 = 4096;

/// Current wall-clock time in nanoseconds since the Unix epoch.
pub(crate) fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Lock-free per-session timestamps for rules 4 and 5.
///
/// Initialized at the current time so signs written before this window started
/// mean waiting until a fresh `Stop` hook fires while this window is watching.
#[derive(Clone, Debug)]
pub(crate) struct TurnMarks {
    inner: Arc<TurnMarksInner>,
}

#[derive(Debug)]
struct TurnMarksInner {
    last_enter_ns: AtomicU64,
    last_subtasks_change_ns: AtomicU64,
    last_idle_or_done_ns: AtomicU64,
    last_subtasks: AtomicUsize,
}

impl Default for TurnMarks {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnMarks {
    pub(crate) fn new() -> Self {
        Self::with_start(now_ns())
    }

    pub(crate) fn with_start(start_ns: u64) -> Self {
        Self {
            inner: Arc::new(TurnMarksInner {
                last_enter_ns: AtomicU64::new(start_ns),
                last_subtasks_change_ns: AtomicU64::new(0),
                last_idle_or_done_ns: AtomicU64::new(0),
                last_subtasks: AtomicUsize::new(usize::MAX),
            }),
        }
    }

    pub(crate) fn note_enter(&self, ns: u64) {
        self.inner.last_enter_ns.fetch_max(ns, Ordering::AcqRel);
    }

    pub(crate) fn note_subtasks_change(&self, ns: u64) {
        self.inner
            .last_subtasks_change_ns
            .fetch_max(ns, Ordering::AcqRel);
    }

    pub(crate) fn note_idle_or_done(&self, ns: u64) {
        self.inner
            .last_idle_or_done_ns
            .fetch_max(ns, Ordering::AcqRel);
    }

    /// Observes one OSC 7501 status update and records subtask changes and
    /// `Idle`/`Done` visits for rule 5.
    #[allow(dead_code)]
    pub(crate) fn observe_status(&self, status: Option<&ProgramStatus>, ns: u64) {
        let Some(status) = status else { return };
        let prev = self
            .inner
            .last_subtasks
            .swap(status.subtasks, Ordering::AcqRel);
        if prev != usize::MAX && prev != status.subtasks {
            self.note_subtasks_change(ns);
        }
        if matches!(status.state, State::Idle | State::Done) {
            self.note_idle_or_done(ns);
        }
    }

    pub(crate) fn last_enter_ns(&self) -> u64 {
        self.inner.last_enter_ns.load(Ordering::Acquire)
    }

    pub(crate) fn last_subtasks_change_ns(&self) -> u64 {
        self.inner.last_subtasks_change_ns.load(Ordering::Acquire)
    }

    pub(crate) fn last_idle_or_done_ns(&self) -> u64 {
        self.inner.last_idle_or_done_ns.load(Ordering::Acquire)
    }
}

/// Serialized contents of `<session_id>-<ppid>.over`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OverSign {
    pub(crate) t: u64,
    pub(crate) pid: u32,
    pub(crate) agent: String,
    #[serde(default)]
    pub(crate) kinds: Vec<String>,
}

/// Second sign observed directly from the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SecondSign {
    ClaudeShell,
    AgyFooter(Vec<String>),
}

/// Both signs agreeing at one instant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Confirmed {
    pub(crate) over: OverSign,
    pub(crate) second: SecondSign,
}

/// Process and session-file queries used by [`evaluate`] (stubbed in tests).
pub(crate) trait ProcEnv {
    fn shell_pid(&self) -> Option<u32>;
    fn is_descendant(&self, shell: u32, pid: u32) -> bool;
    fn process_start_ns(&self, pid: u32) -> Option<u64>;
    fn process_pgid(&self, pid: u32) -> Option<u32>;
    fn front_job(&self, shell: u32) -> Option<u32>;
    /// `Some(false)` only when the full ancestry to `shell` was read with no
    /// intervening agent.
    fn is_inner(&self, shell: u32, pid: u32) -> Option<bool>;
    /// Reads `"status"` from Claude Code's session file for `pid`, only when
    /// the file matches `process_start_ns(pid)`.
    fn claude_session_status(&self, pid: u32) -> Option<String>;
}

/// Ensures `dir` exists as a private `0700` directory (not a symlink).
#[allow(dead_code)]
pub(crate) fn ensure_dir(_dir: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("not implemented"))
}

/// `turn-hook <start|stop> <claude|agy> <dir> <ppid>`. Always exits `0`.
#[allow(dead_code)]
pub(crate) fn run_cli(_args: &[String], _stdin: &mut impl Read) -> i32 {
    0
}

/// Evaluates rules 1–6 once. Returns `Some` only when every rule passes.
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn evaluate(
    _dir: &Path,
    _session_id: u64,
    _program: Program,
    _status: &ProgramStatus,
    _marks: &TurnMarks,
    _screen: &Snapshot,
    _env: &dyn ProcEnv,
    _now_ns: u64,
) -> Option<Confirmed> {
    None
}

/// Rule 7: runs `check` twice separated by `gap` and returns `Some` only when
/// both looks return the exact same [`Confirmed`] sign.
#[allow(dead_code)]
pub(crate) fn confirm_twice(
    _gap: Duration,
    mut _check: impl FnMut() -> Option<Confirmed>,
) -> Option<Confirmed> {
    None
}

#[cfg(test)]
#[path = "turn_over_tests.rs"]
mod tests;
