//! A program in a PTY and the screen it draws, as character cells. It does
//! not depend on the UI framework.
//!
//! VT parsing and screen state come from `alacritty_terminal` (Apache-2.0,
//! maintained with Alacritty, about a dozen small crates), so rusterm does not
//! write its own. Its PTY layer is not used: it cannot clear the inherited
//! environment, it ignores a working folder that does not exist, it exits the
//! whole process when a resize fails, and closing it waits without a limit
//! for a program that ignores SIGHUP. `portable-pty` would add a second
//! dependency tree for what rusterm, a macOS app, does with a few `libc` calls.
//! No `alacritty_terminal` type appears outside this module.
//!
//! ```no_run
//! use rusterm::terminal::{default_shell, SpawnOptions, Terminal};
//!
//! let options = SpawnOptions::new(default_shell()?.program, "/tmp").size(120, 40);
//! let terminal = Terminal::spawn(options, || { /* ask for a new frame */ })?;
//! terminal.write(b"ls\r")?;
//! let screen = terminal.snapshot();
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Each terminal has one I/O thread. It parses output into shared state and
//! calls the wake function once, then stays quiet until [`Terminal::snapshot`]
//! is called, however much output arrives.

mod io;
mod prompt;
mod pty;
mod screen;
mod shell;
mod snapshot;
mod status;

use status::Look as _;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use alacritty_terminal::sync::FairMutex;

pub use prompt::Prompt;
pub use shell::{default_shell, resolve_shell, Shell, ShellError, SHELL_VARIABLE};
pub(crate) use snapshot::{fold, search_needle};
pub use snapshot::{
    Cell, CellFlags, Color, Cursor, CursorShape, DefaultColors, ExitStatus, KeyboardFlags,
    LineSpan, LinkRun, LogicalLine, MouseMode, Position, SearchMatch, Size, Snapshot,
};
pub use status::{BlockKind, LoopStatusSnapshot, ProgramStatus, State};

/// Input waiting for the program to read it. [`Terminal::write`] takes no
/// more than this.
pub const INPUT_LIMIT: usize = 16 * 1024 * 1024;
const MAX_COLUMNS: u16 = 1000;
const MAX_ROWS: u16 = 1000;
const MAX_SCROLLBACK: usize = 100_000;

/// What to run and where.
#[derive(Clone, Debug)]
pub struct SpawnOptions {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The working folder.
    pub cwd: PathBuf,
    /// Variables set for the program. They win over inherited ones and over
    /// `TERM`, `COLORTERM`, `TERM_PROGRAM`, `PWD` and `LC_CTYPE` set by rusterm.
    pub env: Vec<(OsString, OsString)>,
    /// Inherited variables the program does not get.
    pub env_remove: Vec<OsString>,
    /// Start from rusterm's own environment. When false, the program gets
    /// only `env` and the terminal variables.
    pub inherit_env: bool,
    pub columns: u16,
    pub rows: u16,
    /// Lines kept above the screen, at most 100 000.
    pub scrollback: usize,
    /// The colors the screen is drawn with. A program that asks for the
    /// default foreground or background gets these. Without them it gets no
    /// answer.
    pub colors: Option<DefaultColors>,
    /// How long the program gets after SIGHUP before SIGKILL on termination.
    pub hangup_grace: Duration,
}

impl SpawnOptions {
    pub fn new(program: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: Vec::new(),
            env_remove: Vec::new(),
            inherit_env: true,
            columns: 80,
            rows: 24,
            scrollback: 10_000,
            colors: None,
            hangup_grace: io::HANGUP_GRACE,
        }
    }

    pub fn args<I>(mut self, args: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn size(mut self, columns: u16, rows: u16) -> Self {
        self.columns = columns;
        self.rows = rows;
        self
    }
}

#[derive(Debug)]
pub enum SpawnError {
    /// The working folder does not exist or is not a folder.
    Folder(PathBuf),
    /// The PTY or the program could not be started.
    Start {
        program: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpawnError::Folder(path) => {
                write!(f, "working folder {} is not a folder", path.display())
            }
            SpawnError::Start { program, source } => {
                write!(f, "cannot start {}: {source}", program.display())
            }
        }
    }
}

impl std::error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SpawnError::Folder(_) => None,
            SpawnError::Start { source, .. } => Some(source),
        }
    }
}

fn clamp(columns: u16, rows: u16) -> Size {
    Size {
        columns: columns.clamp(2, MAX_COLUMNS),
        rows: rows.clamp(1, MAX_ROWS),
    }
}

/// Bounded reserve inside [`Input`] for already-accepted human keystrokes that
/// hit temporary `WouldBlock` during loop-delivery replay; flushed in FIFO
/// order by `Io::write` on `EVFILT_WRITE` / `queue.wake()`.
const REPLAY_RESERVE_LIMIT: usize = 64 * 1024;

/// Outcome of a guarded loop write carried all the way to `master.write`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardWriteOutcome {
    /// Every byte of the guarded span was written while the expected kernel
    /// foreground job matched.
    Complete,
    /// Zero bytes were written before foreground mismatch, expiry, or close.
    RejectedZero,
    /// At least one byte was written, then the remainder was dropped because
    /// foreground changed, deadline expired, or the PTY closed/errored.
    PartialUnknown,
}

struct GuardSpan {
    id: u64,
    /// Enqueue sequence shared with ordinary writes so late guarded bytes
    /// never overwrite `ends_line` of a newer recorded write.
    order: u64,
    /// Whether the complete original guarded payload ends a line (`prompt::ends_line`).
    /// Applied only once the entire span is written; partial writes always set `false`.
    ends_line: bool,
    /// Whether `Input::seq` has already been incremented once for accepted bytes.
    recorded_write: bool,
    /// Byte offset from the front of `Input::bytes` where this span starts.
    offset: usize,
    /// Remaining bytes belonging to this span (always `> 0` while queued).
    remaining: usize,
    /// Expected kernel foreground `(pgid, leader_born_us)`.
    expected_job: (i32, u64),
    /// Hard wall-clock deadline; once reached, remaining bytes are dropped.
    deadline: Instant,
    /// Optional one-way scheduler stop token checked lock-free before every
    /// `master.write()` covering this span (never blocks ordinary/human writes).
    stop_flag: Option<Arc<AtomicBool>>,
    /// Optional lock-free authorization epoch (e.g. trusted question-clear
    /// epoch) checked before every `master.write()` covering this span.
    auth_guard: Option<AuthEpochGuard>,
    /// True for Loop paste/Enter spans: re-verifies the canonical raw
    /// `LoopStatusSnapshot::check_deliverable()` predicate under the existing
    /// `Screen -> Input` lock order immediately before every `master.write()`.
    require_deliverable_status: bool,
    /// Bytes already handed to `master.write`.
    written: usize,
    /// Result channel waited on without holding `input`/`screen`/`session` locks.
    result: mpsc::SyncSender<GuardWriteOutcome>,
}

/// Lock-free monotonic authorization epoch checked immediately before each
/// guarded `master.write()`. Any mismatch means the authorization was revoked
/// (including `OpenHere -> None` ABA) since the span was authorized.
#[derive(Clone)]
pub struct AuthEpochGuard {
    pub(crate) epoch: Arc<AtomicU64>,
    pub(crate) expected: u64,
}

impl AuthEpochGuard {
    pub fn is_valid(&self) -> bool {
        self.epoch.load(Ordering::Acquire) == self.expected
    }
}

/// Tiny fixed-size streaming state machine detecting true human command submit
/// boundaries across arbitrarily split chunks (never buffers any human text).
/// Recognizes Enter (`\r`, including non-tail `x\ry`) and Kitty Enter
/// (`ESC[13u`), while ignoring `Ctrl+C`, `Alt+Enter`, `ESC[99;5u`, and any `\r`
/// inside bracketed paste (`ESC[200~ ... ESC[201~`, even when delimiters are
/// split across separate writes).
#[derive(Default)]
struct HumanSubmitParser {
    in_paste: bool,
    delim_match: u8,
    kitty_match: u8,
    prev_esc: bool,
}

impl HumanSubmitParser {
    fn feed(&mut self, bytes: &[u8]) -> Option<usize> {
        const PASTE_START: &[u8] = b"\x1b[200~";
        const PASTE_END: &[u8] = b"\x1b[201~";
        const KITTY_ENTER: &[u8] = b"\x1b[13u";

        // `prev_esc` tracks same-batch Alt+Enter (`ESC CR`) only; an
        // independent `WriteUser(ESC)` followed by `WriteUser(CR)` must treat
        // the second call as a real human Enter.
        self.prev_esc = false;
        let mut last_submit_end: Option<usize> = None;
        for (i, &b) in bytes.iter().enumerate() {
            if self.in_paste {
                let expected = PASTE_END[self.delim_match as usize];
                if b == expected {
                    self.delim_match += 1;
                    if self.delim_match as usize == PASTE_END.len() {
                        self.in_paste = false;
                        self.delim_match = 0;
                        self.kitty_match = 0;
                        self.prev_esc = false;
                    }
                } else {
                    self.delim_match = u8::from(b == 0x1b);
                }
                continue;
            }

            // Track bracketed paste start across split chunks.
            let expected_start = PASTE_START[self.delim_match as usize];
            if b == expected_start {
                self.delim_match += 1;
                if self.delim_match as usize == PASTE_START.len() {
                    self.in_paste = true;
                    self.delim_match = 0;
                    self.kitty_match = 0;
                    self.prev_esc = false;
                    continue;
                }
            } else {
                self.delim_match = u8::from(b == 0x1b);
            }

            // Track Kitty Enter (`ESC[13u`) across split chunks.
            let expected_kitty = KITTY_ENTER[self.kitty_match as usize];
            if b == expected_kitty {
                self.kitty_match += 1;
                if self.kitty_match as usize == KITTY_ENTER.len() {
                    last_submit_end = Some(i + 1);
                    self.kitty_match = 0;
                    self.prev_esc = false;
                    continue;
                }
            } else {
                self.kitty_match = u8::from(b == 0x1b);
            }

            // Detect plain Enter (`\r`) outside paste, excluding Alt+Enter (`\x1b\r`).
            if b == b'\r' && !self.prev_esc {
                last_submit_end = Some(i + 1);
            }
            self.prev_esc = b == 0x1b;
        }
        last_submit_end
    }
}

struct Input {
    bytes: VecDeque<u8>,
    deferred_replay: VecDeque<u8>,
    human_parser: HumanSubmitParser,
    human_submit_offsets: VecDeque<usize>,
    deferred_submit_offsets: VecDeque<usize>,
    guard_spans: VecDeque<GuardSpan>,
    next_span_id: u64,
    order: u64,
    ends_line_order: u64,
    closed: bool,
    /// How many writes there were.
    seq: u64,
    /// The last write left no line started.
    ends_line: bool,
}

impl Default for Input {
    fn default() -> Self {
        Self {
            bytes: VecDeque::new(),
            deferred_replay: VecDeque::new(),
            human_parser: HumanSubmitParser::default(),
            human_submit_offsets: VecDeque::new(),
            deferred_submit_offsets: VecDeque::new(),
            guard_spans: VecDeque::new(),
            next_span_id: 1,
            order: 0,
            ends_line_order: 0,
            closed: false,
            seq: 0,
            // Nothing typed yet.
            ends_line: true,
        }
    }
}

impl Input {
    fn record_write(&mut self, bytes: &[u8]) {
        self.order = self.order.wrapping_add(1);
        self.ends_line_order = self.order;
        self.seq += 1;
        self.ends_line = prompt::ends_line(bytes);
    }

    fn record_guarded_write(&mut self, span_index: usize, finished: bool) {
        let (order, first, span_ends_line) = {
            let span = &mut self.guard_spans[span_index];
            let first = !span.recorded_write;
            span.recorded_write = true;
            (span.order, first, span.ends_line)
        };
        if first {
            self.seq += 1;
        }
        if order >= self.ends_line_order {
            self.ends_line = if finished { span_ends_line } else { false };
            self.ends_line_order = order;
        }
    }

    /// Queues bytes that a user or a program on their behalf sends. The
    /// answers to terminal queries do not count.
    fn take(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.bytes.extend(bytes);
        self.record_write(bytes);
    }

    /// Queues an already-accepted human replay batch into the bounded reserve
    /// using the exact same `seq`/`ends_line` update as [`Self::take`].
    /// `Io::write` moves raw bytes out without calling `record_write` again.
    fn take_deferred_replay(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.deferred_replay.extend(bytes);
        self.record_write(bytes);
    }

    fn take_human(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let base = self.bytes.len();
        self.take(bytes);
        if let Some(end) = self.human_parser.feed(bytes) {
            self.human_submit_offsets.push_back(base + end);
            true
        } else {
            false
        }
    }

    fn take_deferred_replay_human(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let base = self.deferred_replay.len();
        self.take_deferred_replay(bytes);
        if let Some(end) = self.human_parser.feed(bytes) {
            self.deferred_submit_offsets.push_back(base + end);
            true
        } else {
            false
        }
    }

    /// Removes only the bytes belonging to `guard_spans[index]`, preserving
    /// every byte before and after it and shifting later span offsets down.
    fn remove_span_bytes(&mut self, index: usize) -> Option<GuardSpan> {
        let span = self.guard_spans.remove(index)?;
        let end = span
            .offset
            .saturating_add(span.remaining)
            .min(self.bytes.len());
        let start = span.offset.min(end);
        let removed = end - start;
        self.bytes.drain(start..end);
        for later in self.guard_spans.iter_mut().skip(index) {
            later.offset = later.offset.saturating_sub(removed);
        }
        for off in &mut self.human_submit_offsets {
            if *off >= end {
                *off = off.saturating_sub(removed);
            }
        }
        Some(span)
    }

    /// Finishes and removes all remaining guard spans with their conservative
    /// outcome (`PartialUnknown` if any byte was written, else `RejectedZero`).
    fn fail_all_spans(&mut self) -> Vec<(mpsc::SyncSender<GuardWriteOutcome>, GuardWriteOutcome)> {
        let spans = std::mem::take(&mut self.guard_spans);
        spans
            .into_iter()
            .map(|span| {
                let outcome = if span.written > 0 {
                    GuardWriteOutcome::PartialUnknown
                } else {
                    GuardWriteOutcome::RejectedZero
                };
                (span.result, outcome)
            })
            .collect()
    }
}

/// What the I/O thread and the handle both use.
struct Shared {
    screen: FairMutex<screen::Screen>,
    input: Mutex<Input>,
    queue: pty::Queue,
    master: File,
    shutdown: AtomicBool,
    /// Set before `shutdown` when all terminals are being ended: the time the
    /// processes get in place of `SpawnOptions::hangup_grace`.
    stop_grace: OnceLock<Duration>,
    /// Set when the wake function was called and no snapshot was taken yet.
    dirty: AtomicBool,
    wake: Box<dyn Fn() + Send + Sync>,
    /// Called with the process id after each batch of output.
    output: Box<dyn Fn(u32) + Send + Sync>,
    /// Called once, when the program ended on its own.
    exited: Box<dyn Fn() + Send + Sync>,
    /// Called when the status of the program is another.
    status: Box<dyn Fn() + Send + Sync>,
    /// Another thread changed the status. The I/O thread calls `status` for
    /// it.
    untold: AtomicBool,
    /// Number of queued/unwritten human command submit boundaries (Enter /
    /// Kitty-13u outside bracketed paste). Decremented only after
    /// `Records::begin_human_turn` is recorded under the `screen` lock.
    human_submit_pending: AtomicU64,
    #[cfg(test)]
    force_would_block: AtomicBool,
    #[cfg(test)]
    suppress_auto_jobs: AtomicBool,
    #[cfg(test)]
    before_master_write_hook: Mutex<Option<BeforeMasterWriteHook>>,
    #[cfg(test)]
    before_human_submit_snapshot_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_human_submit_recorded_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_read_advance_hook: Mutex<Option<ReadAdvanceAuditHook>>,
    #[cfg(test)]
    guarded_write_cap: Mutex<Option<GuardedWriteCap>>,
}

#[cfg(test)]
pub(crate) type BeforeMasterWriteHook = Box<dyn FnOnce(&[u8]) + Send>;

#[cfg(test)]
pub(crate) type ReadAdvanceAuditHook = Box<dyn Fn(u64, u64, bool, bool) + Send>;

#[cfg(test)]
pub(crate) type AfterPartialGuardedWriteHook = Box<dyn FnOnce(usize) + Send>;

#[cfg(test)]
pub(crate) struct GuardedWriteCap {
    pub(crate) max_bytes: usize,
    pub(crate) after_first_chunk: AfterPartialGuardedWriteHook,
}

impl Shared {
    fn input(&self) -> MutexGuard<'_, Input> {
        self.input.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The count of writes, and whether the last left no line started.
    fn typed(&self) -> (u64, bool) {
        let input = self.input();
        (input.seq, input.ends_line)
    }

    fn notify(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }

    fn report_status(&self) {
        let (status_changed, human_turn_cleared) = {
            let mut screen = self.screen.lock();
            let status_changed = screen.status_changed();
            let human_turn_cleared = screen.records.take_human_turn_cleared_notice();
            (status_changed, human_turn_cleared)
        };
        if status_changed || human_turn_cleared {
            (self.status)();
        }
    }

    /// Queue answers to terminal queries. They are dropped when the program
    /// reads nothing and the queue is full.
    fn queue_replies(&self, replies: &[u8]) {
        let mut input = self.input();
        if !input.closed && input.bytes.len() + replies.len() <= INPUT_LIMIT {
            input.bytes.extend(replies);
        }
    }

    fn close_input(&self) {
        let mut input = self.input();
        input.closed = true;
        input.bytes = VecDeque::new();
        input.deferred_replay = VecDeque::new();
        let cleared =
            input.human_submit_offsets.len() as u64 + input.deferred_submit_offsets.len() as u64;
        input.human_submit_offsets.clear();
        input.deferred_submit_offsets.clear();
        if cleared > 0 {
            self.human_submit_pending
                .fetch_sub(cleared, Ordering::Release);
        }
        let notify = input.fail_all_spans();
        drop(input);
        for (tx, outcome) in notify {
            let _ = tx.try_send(outcome);
        }
    }

    #[cfg(test)]
    fn write_guarded(
        &self,
        bytes: &[u8],
        expected_job: (i32, u64),
        timeout: Duration,
    ) -> std::io::Result<GuardWriteOutcome> {
        self.write_guarded_with_stop(bytes, expected_job, timeout, None)
    }

    fn write_guarded_with_stop(
        &self,
        bytes: &[u8],
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
    ) -> std::io::Result<GuardWriteOutcome> {
        self.write_guarded_with_guards(bytes, expected_job, timeout, stop_flag, None, false)
    }

    fn write_guarded_with_guards(
        &self,
        bytes: &[u8],
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
        auth_guard: Option<AuthEpochGuard>,
        require_deliverable_status: bool,
    ) -> std::io::Result<GuardWriteOutcome> {
        if bytes.is_empty() {
            return Ok(GuardWriteOutcome::Complete);
        }
        if expected_job.0 <= 1 {
            return Ok(GuardWriteOutcome::RejectedZero);
        }
        if stop_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
            || auth_guard.as_ref().is_some_and(|guard| !guard.is_valid())
        {
            return Ok(GuardWriteOutcome::RejectedZero);
        }
        let deadline = Instant::now() + timeout;
        let (tx, rx) = mpsc::sync_channel(1);
        let span_id = {
            let mut input = self.input();
            if input.closed {
                return Ok(GuardWriteOutcome::RejectedZero);
            }
            if stop_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
                || auth_guard.as_ref().is_some_and(|guard| !guard.is_valid())
            {
                return Ok(GuardWriteOutcome::RejectedZero);
            }
            #[cfg(test)]
            if self.force_would_block.load(Ordering::Acquire) {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            if !input.deferred_replay.is_empty() || input.bytes.len() + bytes.len() > INPUT_LIMIT {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let offset = input.bytes.len();
            let id = input.next_span_id;
            input.next_span_id = input.next_span_id.wrapping_add(1).max(1);
            input.order = input.order.wrapping_add(1);
            let order = input.order;
            // Do NOT call `input.take(bytes)` here: guarded bytes must not bump
            // `Input::seq` or overwrite `Input::ends_line` before `master.write`
            // actually accepts them.
            input.bytes.extend(bytes);
            input.guard_spans.push_back(GuardSpan {
                id,
                order,
                ends_line: prompt::ends_line(bytes),
                recorded_write: false,
                offset,
                remaining: bytes.len(),
                expected_job,
                deadline,
                stop_flag,
                auth_guard,
                require_deliverable_status,
                written: 0,
                result: tx,
            });
            id
        };
        self.queue.wake();
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(outcome) => Ok(outcome),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Cancel the queued span if the I/O thread has not finished it yet,
                // preventing any late write after the caller timed out.
                let removed = {
                    let mut input = self.input();
                    input
                        .guard_spans
                        .iter()
                        .position(|span| span.id == span_id)
                        .and_then(|idx| input.remove_span_bytes(idx))
                };
                if let Some(span) = removed {
                    Ok(if span.written > 0 {
                        GuardWriteOutcome::PartialUnknown
                    } else {
                        GuardWriteOutcome::RejectedZero
                    })
                } else {
                    Ok(rx.try_recv().unwrap_or(GuardWriteOutcome::PartialUnknown))
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(GuardWriteOutcome::PartialUnknown),
        }
    }

    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut input = self.input();
        if input.closed {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        #[cfg(test)]
        if self.force_would_block.load(Ordering::Acquire) {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        if !input.deferred_replay.is_empty() || input.bytes.len() + bytes.len() > INPUT_LIMIT {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        input.take(bytes);
        drop(input);
        self.queue.wake();
        Ok(())
    }

    fn write_human(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut input = self.input();
        if input.closed {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        #[cfg(test)]
        if self.force_would_block.load(Ordering::Acquire) {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        if !input.deferred_replay.is_empty() || input.bytes.len() + bytes.len() > INPUT_LIMIT {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        if input.take_human(bytes) {
            self.human_submit_pending.fetch_add(1, Ordering::Release);
        }
        drop(input);
        self.queue.wake();
        Ok(())
    }

    fn write_reserved_replay_human(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut input = self.input();
        if input.closed {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        #[cfg(test)]
        let blocked = self.force_would_block.load(Ordering::Acquire);
        #[cfg(not(test))]
        let blocked = false;
        if !blocked
            && input.deferred_replay.is_empty()
            && input.bytes.len() + bytes.len() <= INPUT_LIMIT
        {
            if input.take_human(bytes) {
                self.human_submit_pending.fetch_add(1, Ordering::Release);
            }
            drop(input);
            self.queue.wake();
            return Ok(());
        }
        if input.deferred_replay.len().saturating_add(bytes.len()) > REPLAY_RESERVE_LIMIT {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        if input.take_deferred_replay_human(bytes) {
            self.human_submit_pending.fetch_add(1, Ordering::Release);
        }
        drop(input);
        self.queue.wake();
        Ok(())
    }
}

/// Lightweight cloneable handle for writing input bytes to a running terminal
/// from background threads without owning [`Terminal`].
#[derive(Clone)]
pub struct TerminalWriter {
    shared: Arc<Shared>,
}

impl TerminalWriter {
    /// Queues `bytes` for the PTY without blocking.
    pub fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.shared.write(bytes)
    }
}

/// A running program and its screen. Dropping it terminates the program.
/// [`Terminal::terminate`] does the same without waiting.
///
/// Drop sends SIGHUP to the program's process group and to the foreground
/// job, waits up to half a second, then sends SIGKILL, and reaps the program.
/// It blocks for that time when they ignore SIGHUP. Background jobs that
/// ignore SIGHUP (`nohup`) stay, as in other terminals.
pub struct Terminal {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
    pid: u32,
}

impl Terminal {
    /// Start a program. `wake` says that there is something new to show; it
    /// runs on the I/O thread, so it must only pass the news on.
    pub fn spawn(
        options: SpawnOptions,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, SpawnError> {
        Self::spawn_watched(options, wake, |_| {}, || {}, || {})
    }

    /// As [`Terminal::spawn`], with three more calls on the I/O thread:
    /// `output`, with the process id, after each batch of output, `exited`
    /// when the program ends on its own, and `status` when
    /// [`Terminal::program_status`] is another, which
    /// [`Terminal::acknowledge_status`] also calls on its own thread. Unlike
    /// `wake`, they do not depend on whether a snapshot was taken since the
    /// last one.
    pub fn spawn_watched(
        options: SpawnOptions,
        wake: impl Fn() + Send + Sync + 'static,
        output: impl Fn(u32) + Send + Sync + 'static,
        exited: impl Fn() + Send + Sync + 'static,
        status: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, SpawnError> {
        if !options.cwd.is_dir() {
            return Err(SpawnError::Folder(options.cwd));
        }
        let fail = |source| SpawnError::Start {
            program: options.program.clone(),
            source,
        };
        let size = clamp(options.columns, options.rows);
        let queue = pty::Queue::new().map_err(fail)?;
        let (master, slave, process) = pty::spawn(&options, size).map_err(fail)?;
        queue.watch_master(&master).map_err(fail)?;
        let pid = process.id() as u32;
        let scrollback = options.scrollback.min(MAX_SCROLLBACK);
        let shared = Arc::new(Shared {
            screen: FairMutex::new(screen::Screen::new(size, scrollback, options.colors)),
            input: Mutex::default(),
            queue,
            master,
            shutdown: AtomicBool::new(false),
            stop_grace: OnceLock::new(),
            dirty: AtomicBool::new(false),
            wake: Box::new(wake),
            output: Box::new(output),
            exited: Box::new(exited),
            untold: AtomicBool::new(false),
            human_submit_pending: AtomicU64::new(0),
            status: Box::new(status),
            #[cfg(test)]
            force_would_block: AtomicBool::new(false),
            #[cfg(test)]
            suppress_auto_jobs: AtomicBool::new(false),
            #[cfg(test)]
            before_master_write_hook: Mutex::new(None),
            #[cfg(test)]
            before_human_submit_snapshot_hook: Mutex::new(None),
            #[cfg(test)]
            after_human_submit_recorded_hook: Mutex::new(None),
            #[cfg(test)]
            after_read_advance_hook: Mutex::new(None),
            #[cfg(test)]
            guarded_write_cap: Mutex::new(None),
        });
        let hangup_grace = options.hangup_grace;
        let thread = std::thread::Builder::new()
            .name(format!("terminal {pid}"))
            .spawn({
                let shared = Arc::clone(&shared);
                move || io::run(shared, process, slave, hangup_grace)
            })
            .map_err(fail)?;
        Ok(Self {
            shared,
            thread: Mutex::new(Some(thread)),
            pid,
        })
    }

    /// Ends the program as dropping does, but returns at once: the I/O
    /// thread does the work.
    pub fn terminate(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.queue.wake();
    }

    /// As [`Terminal::terminate`], with `grace` between the hangup and the
    /// kill, and with that time also for the programs that share the group of
    /// a shell that has ended.
    pub(crate) fn terminate_within(&self, grace: Duration) {
        let _ = self.shared.stop_grace.set(grace);
        self.terminate();
    }

    /// As [`Terminal::terminate`], and waits until the program is gone. To
    /// end many terminals in the time of one, terminate them all first.
    pub fn wait(&self) {
        self.terminate();
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            // The wake function may own the last handle. Then this is the
            // I/O thread, which cleans up when the wake function returns.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }

    /// The process id of the program that was started.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Send input, for example keys or pasted text. Does not block. Fails
    /// when the program side is closed, or with `WouldBlock` when the program
    /// has left 16 MiB unread.
    pub fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.shared.write(bytes)
    }

    /// Whether the program side of the PTY input stream is permanently closed.
    pub(crate) fn input_closed(&self) -> bool {
        self.shared.input().closed
    }

    /// Whether previously accepted human replay bytes are still waiting in the
    /// bounded `EVFILT_WRITE` reserve.
    pub(crate) fn has_deferred_replay(&self) -> bool {
        !self.shared.input().deferred_replay.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn set_test_force_would_block(&self, blocked: bool) {
        self.shared
            .force_would_block
            .store(blocked, Ordering::Release);
        if !blocked {
            self.shared.queue.wake();
        }
    }

    #[cfg(test)]
    pub(crate) fn test_deferred_replay_bytes(&self) -> Vec<u8> {
        self.shared
            .input()
            .deferred_replay
            .iter()
            .copied()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn test_input_typed(&self) -> (u64, bool) {
        self.shared.typed()
    }

    #[cfg(test)]
    pub(crate) fn test_close_input(&self) {
        self.shared.close_input();
    }

    #[cfg(test)]
    pub(crate) fn test_apply_osc_status(&self, body: &str, sender_pgid: Option<i32>) {
        let report = status::parse_for_test(body.as_bytes()).expect("valid test OSC 7501 body");
        let jobs = pty::Jobs {
            master: &self.shared.master,
            session: self.pid as libc::pid_t,
        };
        let mut screen = self.shared.screen.lock();
        screen.records.apply(report, sender_pgid);
        screen.records.jobs(self.pid as libc::pid_t, &jobs);
    }

    #[cfg(test)]
    pub(crate) fn test_apply_osc_status_without_jobs(&self, body: &str, sender_pgid: Option<i32>) {
        let report = status::parse_for_test(body.as_bytes()).expect("valid test OSC 7501 body");
        let mut screen = self.shared.screen.lock();
        screen.records.apply(report, sender_pgid);
    }

    #[cfg(test)]
    pub(crate) fn test_refresh_jobs(&self) {
        let jobs = pty::Jobs {
            master: &self.shared.master,
            session: self.pid as libc::pid_t,
        };
        let mut screen = self.shared.screen.lock();
        screen.records.jobs(self.pid as libc::pid_t, &jobs);
    }

    #[cfg(test)]
    pub(crate) fn test_set_root_leader_born(&self, born: u64) {
        let mut screen = self.shared.screen.lock();
        screen.records.set_root_leader_born_for_test(born);
    }

    #[cfg(test)]
    pub(crate) fn set_test_suppress_auto_jobs(&self, suppress: bool) {
        self.shared
            .suppress_auto_jobs
            .store(suppress, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_master_write_hook(&self, hook: Option<BeforeMasterWriteHook>) {
        *self
            .shared
            .before_master_write_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_human_submit_snapshot_hook(
        &self,
        hook: Option<Box<dyn FnOnce() + Send>>,
    ) {
        *self
            .shared
            .before_human_submit_snapshot_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    #[cfg(test)]
    pub(crate) fn set_test_after_human_submit_recorded_hook(
        &self,
        hook: Option<Box<dyn FnOnce() + Send>>,
    ) {
        *self
            .shared
            .after_human_submit_recorded_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    #[cfg(test)]
    pub(crate) fn set_test_after_read_advance_hook(&self, hook: Option<ReadAdvanceAuditHook>) {
        *self
            .shared
            .after_read_advance_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    #[cfg(test)]
    pub(crate) fn set_test_guarded_write_cap(&self, cap: Option<GuardedWriteCap>) {
        *self
            .shared
            .guarded_write_cap
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cap;
    }

    #[cfg(test)]
    pub(crate) fn test_guard_span_count(&self) -> usize {
        self.shared.input().guard_spans.len()
    }

    #[cfg(test)]
    pub(crate) fn test_kernel_fg_pgid(&self) -> Option<i32> {
        use std::os::fd::AsRawFd;
        // SAFETY: read-only query on the open PTY master descriptor owned by this terminal.
        let pgid = unsafe { libc::tcgetpgrp(self.shared.master.as_raw_fd()) };
        (pgid > 0).then_some(pgid)
    }

    /// Returns a lightweight cloneable writer handle for asynchronous PTY writes.
    pub fn writer(&self) -> TerminalWriter {
        TerminalWriter {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Change the size of the PTY and of the screen. At least 2 columns and
    /// 1 row. Take a new snapshot afterwards; the wake function is not called.
    pub fn resize(&self, columns: u16, rows: u16) -> std::io::Result<()> {
        let size = clamp(columns, rows);
        // Under the lock, so output the program draws for the new size is not
        // parsed into the old one.
        let mut screen = self.shared.screen.lock();
        if screen.size() == size {
            return Ok(());
        }
        if let Err(error) = pty::set_size(&self.shared.master, size) {
            // With the program side gone, only the screen is left to resize.
            if !self.shared.input().closed {
                return Err(error);
            }
        }
        screen.resize(size);
        Ok(())
    }

    /// The screen now. Cheap when nothing changed since the last call.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        // Cleared first: a change made after this wakes the caller again.
        self.shared.dirty.store(false, Ordering::Release);
        self.shared.screen.lock().snapshot()
    }

    /// Move the view into the history. Positive `lines` scrolls up. Take a
    /// new snapshot afterwards; the wake function is not called.
    pub fn scroll(&self, lines: i32) {
        self.shared.screen.lock().scroll(lines);
    }

    pub fn scroll_to_bottom(&self) {
        self.shared.screen.lock().scroll_to_bottom();
    }

    /// Clears saved scrollback history and returns the viewport to the bottom.
    /// Take a new snapshot afterwards; the wake function is not called.
    pub fn clear_scrollback(&self) {
        self.shared.screen.lock().clear_scrollback();
    }

    /// Searches across history and screen lines using smart-case matching.
    pub fn search(&self, query: &str) -> Vec<SearchMatch> {
        self.shared.screen.lock().search(query)
    }

    /// Scrolls the viewport so `pos.line` is visible (centered when possible).
    /// Take a new snapshot afterwards; the wake function is not called.
    pub fn scroll_to_position(&self, pos: Position) {
        self.shared.screen.lock().scroll_to_position(pos);
    }

    /// Finds `found`, a match of `query`, where it is now and scrolls to it,
    /// with the screen locked for both. It is where it was, or in an older
    /// line: that is where new output moves it once the scrollback is full.
    /// `None`, and no scrolling, when it is gone.
    pub fn scroll_to_match(&self, query: &str, found: SearchMatch) -> Option<SearchMatch> {
        self.shared.screen.lock().scroll_to_match(query, found)
    }

    /// Reads one physical row (0 = oldest line of history) with wide-char
    /// spacers omitted and each character mapped to its inclusive grid span.
    pub fn line_span(&self, line: usize) -> Option<LineSpan> {
        self.shared.screen.lock().line_span(line)
    }

    /// Reconstructs the wrapped logical line containing `line`.
    pub fn logical_line(&self, line: usize) -> Option<LogicalLine> {
        self.shared.screen.lock().logical_line(line)
    }

    /// The text from `start` to `end`, both included, on the screen or in
    /// the history. A line that wrapped is not broken. `start` must not be
    /// after `end`.
    pub fn text_between(&self, start: Position, end: Position) -> String {
        self.shared.screen.lock().text_between(start, end)
    }

    /// Reads up to `max_lines` logical bottom lines across scrollback history
    /// and the active screen, trimming trailing whitespace on each line.
    pub fn tail_lines(&self, max_lines: usize) -> Vec<String> {
        self.shared.screen.lock().tail_lines(max_lines)
    }

    /// Whether the running program currently has bracketed paste mode
    /// (`DECSET 2004`) enabled. Thread-safe and reads live terminal state
    /// directly rather than any cached UI snapshot.
    pub fn bracketed_paste_enabled(&self) -> bool {
        self.shared.screen.lock().bracketed_paste_enabled()
    }

    /// What the programs in the terminal report of themselves with OSC 7501,
    /// of the most urgent record. `None` without a report.
    pub fn program_status(&self) -> Option<ProgramStatus> {
        self.bring_back();
        self.shared.screen.lock().status()
    }

    /// A job that was stopped and has the terminal again gets its records back
    /// with its next output. One that writes nothing gets them here.
    fn bring_back(&self) {
        #[cfg(test)]
        if self.shared.suppress_auto_jobs.load(Ordering::Acquire) {
            return;
        }
        let jobs = pty::Jobs {
            master: &self.shared.master,
            session: self.pid as libc::pid_t,
        };
        {
            let mut screen = self.shared.screen.lock();
            // Without anything kept, no system call.
            if screen.exit().is_some() || !screen.records.keeps_any() {
                return;
            }
            if !screen.records.keeps(jobs.group()) {
                return;
            }
            screen.records.jobs(jobs.session, &jobs);
        }
        // Not on this thread: who only asks can hold a lock that the one who
        // is told takes too, and the thread of the window does not wait.
        self.shared.untold.store(true, Ordering::Release);
        self.shared.queue.wake();
    }

    /// The user has turned to the terminal: what is done or failed is seen.
    pub fn acknowledge_status(&self) {
        self.shared.screen.lock().records.seen();
        self.shared.report_status();
    }

    /// Raw OSC 7501 snapshot for loop delivery gates (fails closed when no
    /// report exists or when `expected_job` does not match `(PGID, leader_born_us)`).
    pub fn loop_status_snapshot(
        &self,
        expected_job: Option<(i32, u64)>,
    ) -> Option<LoopStatusSnapshot> {
        self.shared
            .screen
            .lock()
            .records
            .loop_status_snapshot(expected_job)
    }

    /// Verifies that the live kernel foreground process group of this terminal
    /// currently matches `(pgid, leader_born_us)` and is alive and non-stopped.
    pub fn verify_live_foreground_job(&self, expected_job: (i32, u64)) -> bool {
        let jobs = pty::Jobs {
            master: &self.shared.master,
            session: self.pid as libc::pid_t,
        };
        jobs.verify_foreground_job(expected_job)
    }

    /// Queries the live kernel foreground process group `(pgid, leader_born_us)`
    /// for this terminal, returning `None` if unavailable, stopped, or unreadable.
    pub fn live_foreground_job(&self) -> Option<(i32, u64)> {
        let jobs = pty::Jobs {
            master: &self.shared.master,
            session: self.pid as libc::pid_t,
        };
        jobs.live_foreground_job()
    }

    /// Queues `bytes` as a guarded span verified against `expected_job` right
    /// before every `master.write()` call (including partial, `EINTR`, and
    /// `WouldBlock` retries) and waits boundedly for completion without holding
    /// terminal locks.
    pub fn write_guarded(
        &self,
        bytes: &[u8],
        expected_job: (i32, u64),
        timeout: Duration,
    ) -> std::io::Result<GuardWriteOutcome> {
        self.shared
            .write_guarded_with_stop(bytes, expected_job, timeout, None)
    }

    /// Same as [`Self::write_guarded`], additionally checking a lock-free
    /// one-way `stop_flag` right before every `master.write()` call covering
    /// this span. Never blocks or removes non-guarded/human bytes.
    pub fn write_guarded_with_stop(
        &self,
        bytes: &[u8],
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
    ) -> std::io::Result<GuardWriteOutcome> {
        self.shared
            .write_guarded_with_stop(bytes, expected_job, timeout, stop_flag)
    }

    /// Queues ordinary human input bytes and tracks true human command submit
    /// boundaries (Enter / Kitty-13u outside bracketed paste).
    pub fn write_user(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.shared.write_human(bytes)
    }

    /// Replays buffered human input bytes through the bounded reserve while
    /// preserving human command submit boundary tracking.
    pub fn write_reserved_replay_user(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.shared.write_reserved_replay_human(bytes)
    }

    /// Returns true while a human command submission is queued, partially
    /// written, or awaiting fresh same-job `Working -> Done/Idle` completion.
    pub fn is_human_turn_blocking(&self) -> bool {
        self.shared.human_submit_pending.load(Ordering::Acquire) > 0
            || self.shared.screen.lock().records.human_turn_blocking()
    }

    /// Same as [`Self::write_guarded_with_stop`], additionally verifying a
    /// lock-free [`AuthEpochGuard`] immediately before every `master.write()`.
    pub fn write_guarded_with_guards(
        &self,
        bytes: &[u8],
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
        auth_guard: Option<AuthEpochGuard>,
    ) -> std::io::Result<GuardWriteOutcome> {
        self.shared.write_guarded_with_guards(
            bytes,
            expected_job,
            timeout,
            stop_flag,
            auth_guard,
            false,
        )
    }

    /// Loop paste/Enter guarded write: additionally re-verifies the canonical
    /// raw `LoopStatusSnapshot::check_deliverable()` predicate for
    /// `expected_job` under `Screen -> Input` lock order before every write.
    pub fn write_loop_guarded(
        &self,
        bytes: &[u8],
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
        auth_guard: Option<AuthEpochGuard>,
    ) -> std::io::Result<GuardWriteOutcome> {
        self.shared.write_guarded_with_guards(
            bytes,
            expected_job,
            timeout,
            stop_flag,
            auth_guard,
            true,
        )
    }

    /// `None` while the program runs.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.shared.screen.lock().exit()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // After `terminate`, there is nothing to wait for.
        if self.shared.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        self.wait();
    }
}

#[cfg(test)]
pub(crate) fn snapshot_from_vt(columns: u16, rows: u16, bytes: &[u8]) -> Snapshot {
    let mut screen = screen::Screen::new(clamp(columns, rows), 0, None);
    let mut parser = screen::Parser::default();
    screen.advance(&mut parser, bytes, || None, || (0, true));
    (*screen.snapshot()).clone()
}

#[cfg(test)]
pub(crate) fn program_status_from_vt(bytes: &[u8]) -> Option<ProgramStatus> {
    let mut screen = screen::Screen::new(clamp(80, 24), 0, None);
    screen.advance(&mut screen::Parser::default(), bytes, || None, || (0, true));
    screen.status()
}

impl fmt::Debug for Terminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Terminal")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::screen::{MAX_MATCHES, MAX_QUERY_CHARS};
    use super::*;
    use crate::home::Alone;

    fn spawn_sh(script: &str, cols: u16, rows: u16) -> (Terminal, mpsc::Receiver<()>) {
        let mut opts = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", script])
            .env("PATH", "/usr/bin:/bin")
            .size(cols, rows);
        opts.alone();
        let (tx, rx) = mpsc::channel();
        let terminal = Terminal::spawn(opts, move || {
            let _ = tx.send(());
        })
        .expect("spawn");
        (terminal, rx)
    }

    fn wait_for(
        terminal: &Terminal,
        rx: &mpsc::Receiver<()>,
        pred: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let snap = terminal.snapshot();
            if pred(&snap) {
                return snap;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                rx.recv_timeout(left).is_ok(),
                "timed out; exit={:?}\n{}",
                snap.exit,
                snap.text()
            );
        }
    }

    #[test]
    fn snapshot_tracks_mouse_sgr_alternate_scroll_and_kitty_keyboard_modes() {
        let script = "printf '\\033[?1000h\\033[?1006h\\033[>1uREADY1\\n'; \
                      read x; \
                      printf '\\033[?1002hREADY2\\n'; \
                      read x; \
                      printf '\\033[?1003h\\033[?1007lREADY3\\n'; \
                      read x";
        let (term, rx) = spawn_sh(script, 80, 10);

        let snap = wait_for(&term, &rx, |s| s.text().contains("READY1"));
        assert_eq!(snap.mouse_mode, MouseMode::Click);
        assert!(snap.sgr_mouse);
        assert!(snap.alternate_scroll);
        assert!(snap.keyboard_flags.contains(KeyboardFlags::DISAMBIGUATE));

        term.write(b"\r").unwrap();
        let snap = wait_for(&term, &rx, |s| s.text().contains("READY2"));
        assert_eq!(snap.mouse_mode, MouseMode::Drag);
        assert!(snap.sgr_mouse);

        term.write(b"\r").unwrap();
        let snap = wait_for(&term, &rx, |s| s.text().contains("READY3"));
        assert_eq!(snap.mouse_mode, MouseMode::Motion);
        assert!(!snap.alternate_scroll);
    }

    #[test]
    fn scroll_to_match_follows_a_match_up_a_full_scrollback() {
        let script = "i=0; while [ $i -lt 90 ]; do echo row-$i; i=$((i+1)); done; \
                      echo 'x needle'; i=0; while [ $i -lt 30 ]; do echo a-$i; i=$((i+1)); done; \
                      echo READY; read x; echo 1; echo 2; echo DONE; \
                      i=0; while [ $i -lt 90 ]; do read x; echo b-$i; i=$((i+1)); done";
        let mut options = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", script])
            .size(40, 8);
        options.scrollback = 50;
        options.alone();
        let term = Terminal::spawn(options, || {}).unwrap();
        let wait = |line: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !term.tail_lines(3).iter().any(|found| found == line) {
                assert!(std::time::Instant::now() < deadline, "no {line}");
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        };
        wait("READY");
        let found = term.search("needle")[0];
        term.write(b"\r").unwrap();
        wait("DONE");

        let now = term.scroll_to_match("needle", found).expect("still there");
        // The typed line and three more.
        assert_eq!(now.start.line, found.start.line - 4);
        assert_eq!(now.start.column, found.start.column);
        assert_eq!(vec![now], term.search("needle"));
        assert!(term.snapshot().text().contains("x needle"));

        // Gone from the scrollback: the view stays.
        for _ in 0..90 {
            term.write(b"\r").unwrap();
        }
        wait("b-89");
        term.scroll_to_bottom();
        let view = term.snapshot().text();
        assert_eq!(term.scroll_to_match("needle", now), None);
        assert_eq!(term.snapshot().text(), view);
    }

    #[test]
    fn search_keeps_the_newest_matches_and_refuses_a_very_long_query() {
        let script = "i=0; while [ $i -lt 1500 ]; do echo hit hit; i=$((i+1)); done; \
                      echo END; read x";
        let mut options = SpawnOptions::new("/bin/sh", "/").args(["-c", script]);
        options.alone();
        let term = Terminal::spawn(options, || {}).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !term.tail_lines(3).iter().any(|line| line == "END") {
            assert!(std::time::Instant::now() < deadline, "no output");
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let matches = term.search("hit");
        assert_eq!(matches.len(), MAX_MATCHES);
        assert!(matches.windows(2).all(|pair| pair[0].end < pair[1].start));
        // The newest are kept: 500 rows of two, up to the row above `END`.
        let snapshot = term.snapshot();
        let last_row = snapshot.history + usize::from(snapshot.size.rows) - 1;
        assert!(matches[MAX_MATCHES - 1].start.line >= last_row - 2);
        assert_eq!(
            matches[MAX_MATCHES - 1].start.line - matches[0].start.line,
            499
        );
        assert!(term.search(&"h".repeat(MAX_QUERY_CHARS + 1)).is_empty());
    }

    #[test]
    fn clear_scrollback_clears_history_and_returns_to_bottom() {
        let script = "i=0; while [ $i -lt 40 ]; do echo row-$i; i=$((i+1)); done; echo DONE";
        let (term, rx) = spawn_sh(script, 40, 8);
        let snap = wait_for(&term, &rx, |s| {
            s.exit.is_some() && s.text().contains("DONE")
        });
        assert!(snap.history > 0, "expected scrollback history");

        term.scroll(10);
        let scrolled = term.snapshot();
        assert!(scrolled.scroll_offset > 0);

        term.clear_scrollback();
        let cleared = term.snapshot();
        assert_eq!(cleared.history, 0);
        assert_eq!(cleared.scroll_offset, 0);
        assert!(cleared.text().contains("DONE"));
    }

    #[test]
    fn search_is_smart_case_handles_wide_chars_and_scroll_to_position_centers() {
        let script = "echo 'Alpha beta'; \
                      echo 'a中b alpha'; \
                      i=0; while [ $i -lt 30 ]; do echo filler-$i; i=$((i+1)); done; \
                      echo 'ALPHA end'";
        let (term, rx) = spawn_sh(script, 40, 8);
        let snap = wait_for(&term, &rx, |s| {
            s.exit.is_some() && s.text().contains("ALPHA end")
        });
        assert!(snap.history > 10);

        // Lowercase query -> case-insensitive smart-case.
        let lower = term.search("alpha");
        assert_eq!(lower.len(), 3, "matches: {lower:?}");
        assert!(lower[0].start < lower[1].start && lower[1].start < lower[2].start);

        // Uppercase query -> case-sensitive smart-case.
        let upper = term.search("ALPHA");
        assert_eq!(upper.len(), 1, "matches: {upper:?}");
        assert_eq!(upper[0].start.line, lower[2].start.line);

        // Wide character match spans both cells of `中` (column 1..=2).
        let wide = term.search("中b");
        assert_eq!(wide.len(), 1, "wide matches: {wide:?}");
        assert_eq!(wide[0].start.column, 1);
        assert_eq!(wide[0].end.column, 3);

        // Scrolling to the earliest match in scrollback brings it into view.
        term.scroll_to_position(lower[0].start);
        let scrolled = term.snapshot();
        assert!(scrolled.scroll_offset > 0);
        assert!(scrolled.text().contains("Alpha beta"));
    }

    #[test]
    fn line_span_and_logical_line_reconstruct_wrapped_rows() {
        let script = "printf '0123456789abcdefghijKLMNO\\nshort\\n'";
        let (term, rx) = spawn_sh(script, 10, 8);
        let snap = wait_for(&term, &rx, |s| {
            s.exit.is_some() && s.text().contains("short")
        });

        let first_line = snap.history;
        let span0 = term.line_span(first_line).unwrap();
        assert!(span0.wrapped);
        assert_eq!(span0.text, "0123456789");

        let logical = term.logical_line(first_line + 1).unwrap();
        assert_eq!(logical.start_line, first_line);
        assert_eq!(logical.end_line, first_line + 2);
        assert_eq!(logical.text, "0123456789abcdefghijKLMNO");
        assert_eq!(logical.cells.len(), logical.text.len());
    }

    struct PrivateCaptureDir {
        path: PathBuf,
    }

    impl PrivateCaptureDir {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rusterm-fg-span-{label}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .expect("create private 0700 capture dir");
            Self { path }
        }

        fn capture_path(&self) -> PathBuf {
            self.path.join("capture.bin")
        }
    }

    impl Drop for PrivateCaptureDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct CaptureTerm {
        dir: PrivateCaptureDir,
        term: Terminal,
    }

    impl std::ops::Deref for CaptureTerm {
        type Target = Terminal;

        fn deref(&self) -> &Self::Target {
            &self.term
        }
    }

    impl Drop for CaptureTerm {
        fn drop(&mut self) {
            self.term.terminate();
            self.term.wait();
        }
    }

    fn spawn_capture_terminal(label: &str) -> (CaptureTerm, (i32, u64)) {
        use std::ffi::OsStr;
        let dir = PrivateCaptureDir::new(label);
        let capture = dir.capture_path();
        let mut opts = SpawnOptions::new("/bin/sh", &dir.path)
            .args([
                OsStr::new("-c"),
                OsStr::new("stty raw -echo && exec /bin/cat > \"$1\""),
                OsStr::new("--"),
                capture.as_os_str(),
            ])
            .env("PATH", "/usr/bin:/bin")
            .size(80, 24);
        opts.alone();
        let term = Terminal::spawn(opts, || {}).expect("spawn private capture terminal");
        let term = CaptureTerm { dir, term };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !capture.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for capture file creation after stty raw -echo"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let fg_job = loop {
            if let Some(job) = term.live_foreground_job() {
                break job;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for live_foreground_job"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        (term, fg_job)
    }

    fn wait_capture_bytes(
        path: &std::path::Path,
        expected_len: usize,
        timeout: Duration,
    ) -> Vec<u8> {
        let deadline = Instant::now() + timeout;
        loop {
            let data = std::fs::read(path).unwrap_or_default();
            if data.len() >= expected_len || Instant::now() >= deadline {
                return data;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn partial_guarded_paste_cut_at_embedded_cr_reports_partial_unknown_and_ends_line_false() {
        let (term, fg_job) = spawn_capture_terminal("partial-cr");
        let capture = term.dir.capture_path();
        let full = b"\x1b[200~MSG\rTAIL\x1b[201~";
        let prefix = b"\x1b[200~MSG\r";
        let (seq_before, ends_before) = term.test_input_typed();
        assert!(ends_before, "fresh terminal starts with ends_line=true");

        let capture_cb = capture.clone();
        let seen_prefix = Arc::new(AtomicBool::new(false));
        let seen_prefix_cb = Arc::clone(&seen_prefix);
        term.set_test_guarded_write_cap(Some(GuardedWriteCap {
            max_bytes: prefix.len(),
            after_first_chunk: Box::new(move |written| {
                assert_eq!(written, prefix.len(), "cap must cut exactly at embedded CR");
                let got = wait_capture_bytes(&capture_cb, prefix.len(), Duration::from_secs(2));
                assert_eq!(
                    got, prefix,
                    "child must actually receive exact partial prefix"
                );
                assert!(got.ends_with(b"\r"), "prefix must end on embedded CR");
                seen_prefix_cb.store(true, Ordering::Release);
                // Expire the guarded write deadline outside `input` lock so the
                // remainder (`TAIL\x1b[201~`) is dropped by deadline expiry
                // (not a foreground switch) while keeping the PTY alive.
                std::thread::sleep(Duration::from_millis(250));
            }),
        }));

        let outcome = term
            .write_guarded(full, fg_job, Duration::from_millis(180))
            .expect("write_guarded must return outcome");
        assert!(seen_prefix.load(Ordering::Acquire));
        assert_eq!(outcome, GuardWriteOutcome::PartialUnknown);

        let (seq_after, ends_after) = term.test_input_typed();
        assert_eq!(
            seq_after,
            seq_before + 1,
            "partial write must bump seq once"
        );
        let got = wait_capture_bytes(&capture, full.len(), Duration::from_millis(150));
        assert_eq!(
            got, prefix,
            "remainder after embedded CR must never be delivered"
        );
        assert!(
            !ends_after,
            "partial guarded paste cut at embedded CR must leave ends_line=false"
        );

        // Control: a complete Enter after the partial drop marks ends_line=true.
        term.write(b"\r").expect("control Enter write");
        assert!(term.test_input_typed().1);
        term.terminate();
        term.wait();
    }

    #[test]
    fn rejected_zero_guarded_write_preserves_seq_and_ends_line() {
        let (term, fg_job) = spawn_capture_terminal("rejected-zero");
        let capture = term.dir.capture_path();
        let wrong_job = (fg_job.0, fg_job.1.wrapping_add(1));
        let (seq0, ends0) = term.test_input_typed();
        assert!(ends0);

        let outcome = term
            .write_guarded(b"\x1b[200~NOPE\x1b[201~", wrong_job, Duration::from_secs(1))
            .expect("write_guarded");
        assert_eq!(outcome, GuardWriteOutcome::RejectedZero);
        assert_eq!(term.test_input_typed(), (seq0, true));
        assert!(wait_capture_bytes(&capture, 1, Duration::from_millis(120)).is_empty());

        // With an existing partial human write, RejectedZero preserves ends_line=false.
        term.write(b"abc").expect("human partial write");
        let (seq1, ends1) = term.test_input_typed();
        assert_eq!(seq1, seq0 + 1);
        assert!(!ends1);

        let outcome2 = term
            .write_guarded(
                b"\x1b[200~NOPE2\r\x1b[201~",
                wrong_job,
                Duration::from_secs(1),
            )
            .expect("write_guarded 2");
        assert_eq!(outcome2, GuardWriteOutcome::RejectedZero);
        assert_eq!(term.test_input_typed(), (seq1, false));
        let got = wait_capture_bytes(&capture, 3, Duration::from_secs(1));
        assert_eq!(got, b"abc");
        term.terminate();
        term.wait();
    }

    #[test]
    fn guard_span_boundaries_preserve_prefix_suffix_and_later_human_ends_line() {
        let (term, fg_job) = spawn_capture_terminal("boundaries");
        let capture = term.dir.capture_path();
        let wrong_job = (fg_job.0, fg_job.1.wrapping_add(1));
        let (seq0, _) = term.test_input_typed();

        let (hold_tx, hold_rx) = mpsc::channel();
        let (entered_tx, entered_rx) = mpsc::channel();
        term.set_test_before_master_write_hook(Some(Box::new(move |_| {
            let _ = entered_tx.send(());
            let _ = hold_rx.recv_timeout(Duration::from_secs(3));
        })));

        // Trigger the hook with the ordinary prefix.
        term.write(b"PRE:").expect("prefix write");
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("io thread must enter before_master_write_hook");

        let t1_shared = Arc::clone(&term.shared);
        let h1 = std::thread::spawn(move || {
            t1_shared
                .write_guarded(
                    b"\x1b[200~DROP1\x1b[201~",
                    wrong_job,
                    Duration::from_secs(2),
                )
                .expect("span 1")
        });
        let wait_span = |want: usize| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while term.test_guard_span_count() < want {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {want} spans"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait_span(1);

        term.write(b"MID:").expect("middle human write");

        let t2_shared = Arc::clone(&term.shared);
        let h2 = std::thread::spawn(move || {
            t2_shared
                .write_guarded(b"OK2", fg_job, Duration::from_secs(2))
                .expect("span 2")
        });
        wait_span(2);

        term.write(b"END\r").expect("late human Enter write");

        // Release Io::write to drain everything in order.
        let _ = hold_tx.send(());
        let o1 = h1.join().expect("join span 1");
        let o2 = h2.join().expect("join span 2");
        assert_eq!(o1, GuardWriteOutcome::RejectedZero);
        assert_eq!(o2, GuardWriteOutcome::Complete);

        let expected = b"PRE:MID:OK2END\r";
        let got = wait_capture_bytes(&capture, expected.len(), Duration::from_secs(2));
        assert_eq!(got, expected);
        assert_eq!(
            term.test_input_typed(),
            (seq0 + 4, true),
            "PRE/MID/OK2/END must count 4 (DROP1 excluded) and END\\r decides ends_line=true"
        );
        term.terminate();
        term.wait();
    }

    #[test]
    fn guarded_write_deadline_and_close_never_late_write() {
        // Subcase A: deadline expiry while queued cancels before write.
        let (term, fg_job) = spawn_capture_terminal("deadline");
        let capture = term.dir.capture_path();
        let (hold_tx, hold_rx) = mpsc::channel();
        let (entered_tx, entered_rx) = mpsc::channel();
        term.set_test_before_master_write_hook(Some(Box::new(move |_| {
            let _ = entered_tx.send(());
            let _ = hold_rx.recv_timeout(Duration::from_secs(3));
        })));
        term.write(b"A:").expect("trigger hook");
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook entered");

        let outcome = term
            .write_guarded(b"LATE", fg_job, Duration::from_millis(80))
            .expect("expired guarded write");
        assert_eq!(outcome, GuardWriteOutcome::RejectedZero);

        let _ = hold_tx.send(());
        term.write(b"OK\r").expect("sentinel");
        let got = wait_capture_bytes(&capture, b"A:OK\r".len(), Duration::from_secs(2));
        assert_eq!(got, b"A:OK\r", "expired span must never late-write");
        term.terminate();
        term.wait();

        // Subcase B: close_input while pending rejects with zero bytes written.
        let (term2, fg_job2) = spawn_capture_terminal("close");
        let capture2 = term2.dir.capture_path();
        let (hold2_tx, hold2_rx) = mpsc::channel();
        let (entered2_tx, entered2_rx) = mpsc::channel();
        term2.set_test_before_master_write_hook(Some(Box::new(move |_| {
            let _ = entered2_tx.send(());
            let _ = hold2_rx.recv_timeout(Duration::from_secs(3));
        })));
        term2.write(b"B:").expect("trigger hook 2");
        entered2_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook 2 entered");

        let shared2 = Arc::clone(&term2.shared);
        let h2 = std::thread::spawn(move || {
            shared2
                .write_guarded(b"CLOSED", fg_job2, Duration::from_secs(2))
                .expect("closed guarded write")
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while term2.test_guard_span_count() < 1 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for close span"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        term2.test_close_input();
        let _ = hold2_tx.send(());
        assert_eq!(
            h2.join().expect("join close span"),
            GuardWriteOutcome::RejectedZero
        );
        let got2 = wait_capture_bytes(&capture2, b"B:".len() + 6, Duration::from_millis(150));
        assert!(
            !got2.windows(6).any(|w| w == b"CLOSED"),
            "closed span must never be written: {got2:?}"
        );
        assert!(
            b"B:".starts_with(&got2),
            "closed capture may only contain prefix of B:: {got2:?}"
        );
        term2.terminate();
        term2.wait();

        // Subcase C: real terminate() while hook is blocked rejects with zero bytes written.
        let (term3, fg_job3) = spawn_capture_terminal("terminate");
        let capture3 = term3.dir.capture_path();
        let (hold3_tx, hold3_rx) = mpsc::channel();
        let (entered3_tx, entered3_rx) = mpsc::channel();
        term3.set_test_before_master_write_hook(Some(Box::new(move |_| {
            let _ = entered3_tx.send(());
            let _ = hold3_rx.recv_timeout(Duration::from_secs(3));
        })));
        term3.write(b"C:").expect("trigger hook 3");
        entered3_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook 3 entered");

        let shared3 = Arc::clone(&term3.shared);
        let h3 = std::thread::spawn(move || {
            shared3
                .write_guarded(b"TERMD", fg_job3, Duration::from_secs(2))
                .expect("terminated guarded write")
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while term3.test_guard_span_count() < 1 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for terminate span"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        term3.terminate();
        let _ = hold3_tx.send(());
        assert_eq!(
            h3.join().expect("join terminate span"),
            GuardWriteOutcome::RejectedZero
        );
        term3.wait();
        let got3 = wait_capture_bytes(&capture3, b"C:".len() + 5, Duration::from_millis(150));
        assert!(
            !got3.windows(5).any(|w| w == b"TERMD"),
            "terminated span must never be written: {got3:?}"
        );
        assert!(
            b"C:".starts_with(&got3),
            "terminated capture may only contain prefix of C:: {got3:?}"
        );
    }
}
