//! UI-independent session transport boundary.
//!
//! [`SessionTransport`] decouples [`crate::live::Live`] and control-plane
//! callers from whether a session's PTY lives in-process ([`InProcessTransport`])
//! or in a background `rustermd` daemon process.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::deliver::{half_written_after, try_now, Answer, Direct, Message};
use crate::input;
use crate::terminal::{
    ExitStatus, GuardWriteOutcome, LogicalLine, Position, ProgramStatus, Prompt, SearchMatch,
    Snapshot, State, Terminal,
};

/// Delay between pasting control-plane input and sending the trailing `\r`
/// submit byte, so Ink / Claude Code / Codex TUIs finish ingesting multi-line
/// bracketed pastes before treating `\r` as submit.
pub const CONTROL_SUBMIT_DELAY: Duration = Duration::from_millis(35);

/// Resolves the Control Plane UDS socket path using an explicit `RUSTERM_SOCKET`
/// override when non-empty, falling back to `/tmp/rusterm-ctl-<euid>.sock`.
pub fn resolve_control_socket_path(override_env: Option<&OsStr>) -> PathBuf {
    if let Some(path) = override_env.filter(|v| !v.is_empty()) {
        return PathBuf::from(path);
    }
    crate::control::default_socket_path()
}

/// Returns the Control Plane UDS socket path for this user (honoring
/// `RUSTERM_SOCKET` when set and non-empty).
pub fn default_control_socket_path() -> PathBuf {
    let path =
        resolve_control_socket_path(std::env::var_os(crate::names::var!("SOCKET")).as_deref());
    crate::instance_socket(path, "ctl")
}

/// Takes the answer of a search. It is dropped without a call when a newer
/// search of the same transport replaces it before it starts.
pub type SearchDone = Box<dyn FnOnce(Option<Vec<SearchMatch>>) + Send>;

/// Takes the text of [`SessionTransport::copy_between`]. `None` when it could
/// not be read.
pub type CopyDone = Box<dyn FnOnce(Option<String>) + Send>;

/// Takes the answer of [`SessionTransport::follow_match`].
pub type FollowDone = Box<dyn FnOnce(Option<SearchMatch>) + Send>;

/// Takes the answer of [`SessionTransport::clear_later`].
pub type ClearDone = Box<dyn FnOnce(bool) + Send>;

/// A session at the moment when something is about to be typed into it.
pub struct Now {
    pub screen: Arc<Snapshot>,
    pub exit: Option<ExitStatus>,
    pub status: Option<ProgramStatus>,
    /// As [`SessionTransport::user_input_seq`].
    pub typed: u64,
}

impl Now {
    pub fn is_claude_code(&self) -> bool {
        let app = self
            .status
            .as_ref()
            .and_then(|status| status.app.as_deref());
        app == Some("claude-code")
    }
}

/// Writes, each after its pause.
pub type Steps = Vec<(Duration, Vec<u8>)>;

/// Says what to type into a session as it is now. Nothing for no steps.
pub type MakeSteps = Box<dyn FnOnce(&Now) -> Steps + Send>;

/// Hears whether the first step was typed.
pub type SentDone = Box<dyn FnOnce(bool) + Send>;

/// Returns when the input behind it may go on, or when it is told to stop.
pub type Hold = Box<dyn FnOnce(&dyn Fn() -> bool) + Send>;

/// Abstract transport to a single running terminal session.
///
/// Implementations must be `Send + Sync` and strictly free of GUI types so
/// both the in-process GUI and headless background daemon / control-plane
/// services can share one boundary.
///
/// No method has a default: an empty one made Find and Clear do nothing in
/// the tabs of `rustermd`.
pub trait SessionTransport: Send + Sync {
    /// Sends bytes originating from human keyboard/clipboard input.
    ///
    /// Increments [`Self::user_input_seq`] monotonically on success for
    /// non-empty writes.
    fn write_user(&self, bytes: &[u8]) -> io::Result<()>;

    /// Sends the wheel of the mouse as arrow keys. In contrast to the keys it
    /// does not make a half written line.
    fn write_wheel(&self, bytes: &[u8]) -> io::Result<()> {
        self.write_user(bytes)
    }

    /// Sends programmatic input (e.g. from the Control Plane or auto-nudge).
    ///
    /// Checks live bracketed-paste mode, encodes `text` with
    /// [`crate::input::paste`], NEVER calls [`Self::acknowledge_status`], and
    /// NEVER increments [`Self::user_input_seq`]. When `submit` is `true`,
    /// writes a trailing `\r` after [`CONTROL_SUBMIT_DELAY`] (35 ms) so TUI
    /// apps reliably submit multi-line bracketed pastes.
    fn send_control_input(&self, text: &str, submit: bool) -> io::Result<()>;

    /// Resizes the terminal grid to `cols` × `rows` with optional cell pixel
    /// dimensions `(cell_w, cell_h)`.
    fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> io::Result<()>;

    /// Scrolls the viewport into scrollback history. Positive `delta_lines`
    /// scrolls up.
    fn scroll(&self, delta_lines: i32);

    /// Returns the viewport to the live bottom of the terminal.
    fn scroll_to_bottom(&self);

    /// Returns the latest immutable screen snapshot.
    fn snapshot(&self) -> Arc<Snapshot>;

    /// Fetches the live screen snapshot right now (for example from `rustermd`
    /// when a tab is hidden). May wait, so the thread that draws does not call it.
    fn fresh_snapshot(&self) -> io::Result<Arc<Snapshot>>;

    /// Returns up to `max_lines` logical bottom lines across scrollback
    /// history and visible screen rows, with trailing whitespace trimmed.
    fn tail_lines(&self, max_lines: usize) -> Vec<String>;

    /// Extracts text between two scrollback/screen positions (inclusive).
    fn text_between(&self, start: Position, end: Position) -> String;

    /// [`Self::text_between`] for the thread that draws: `done` gets the text
    /// before this returns, or later from another thread.
    fn copy_between(&self, start: Position, end: Position, done: CopyDone);

    /// Returns `(exit_status, program_status)` for this session.
    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>);

    /// Marks terminal `Done` / `Error` OSC 7501 results as seen by the user.
    fn acknowledge_status(&self);

    /// Whether the shell shows an empty prompt.
    fn prompt(&self) -> Prompt;

    /// Types `line` and one Enter when the prompt is empty
    /// ([`Terminal::type_at_prompt`]). An error says that it is not known
    /// whether the line was typed: it must not be sent again.
    fn type_at_prompt(&self, line: &str) -> io::Result<Prompt>;

    /// Returns the OS PID of the root shell/program, if known.
    fn pid(&self) -> Option<u32>;

    /// Requests termination of the session without blocking.
    fn terminate(&self);

    /// Waits until a terminated session has finished exiting. Returns at once
    /// for a remote transport, which does not own the child process.
    fn wait(&self);

    /// Monotonic counter incremented ONLY on [`Self::write_user`], never on
    /// [`Self::send_control_input`].
    fn user_input_seq(&self) -> u64;

    /// Searches scrollback and visible screen for `query` and hands the
    /// matches to `done`: before this returns, or later from another thread.
    fn search(&self, query: &str, done: SearchDone);

    /// Scrolls the viewport so `pos` is visible.
    fn scroll_to_match(&self, query: &str, found: SearchMatch) -> Option<SearchMatch>;

    /// Clears scrollback history. False when it was not cleared.
    fn clear_scrollback(&self) -> bool;

    /// [`Self::scroll_to_match`] for the thread that draws: `done` gets the
    /// answer before this returns, or later from another thread. It is
    /// dropped when the session closes first.
    fn follow_match(&self, query: &str, found: SearchMatch, done: FollowDone);

    /// [`Self::clear_scrollback`] in the same way.
    fn clear_later(&self, done: ClearDone);

    /// Asks how the session is, right before `make` says what to type, and
    /// scrolls to the bottom when something was typed. Without an answer
    /// nothing is typed. For the thread that draws: `done` hears of it before
    /// this returns, or later from another thread. It is dropped when the
    /// session closes first. `size` is about how many bytes it will be.
    fn write_checked(&self, size: usize, make: MakeSteps, done: SentDone) -> io::Result<()>;

    /// Human-originated counterpart of [`Self::write_checked`]: re-checks live
    /// terminal modes via `look`/`make`, then writes each step through the real
    /// human input channel (`WriteUser`) so `user_input_seq`, `half_written`,
    /// and held-lock FIFO replay apply identically.
    fn write_user_checked(&self, size: usize, make: MakeSteps, done: SentDone) -> io::Result<()> {
        self.write_checked(size, make, done)
    }

    /// Explicit human-clicked command execution (`Live::run_shown`) sent as one
    /// atomic guard-protected batch on daemon transports (`WriteHumanCommandSteps`).
    /// Never buffers behind a busy loop delivery lock and never falls back to
    /// step-by-step `WriteUser` after dispatch.
    fn write_human_command_checked(
        &self,
        size: usize,
        make: MakeSteps,
        done: SentDone,
    ) -> io::Result<()> {
        self.write_user_checked(size, make, done)
    }

    /// Types a message next to a draft of the user, never into it. Tries once,
    /// and waits for the end, so the thread that draws does not call it.
    fn deliver(&self, message: Message) -> Answer;

    /// Later input waits until `until` returns.
    fn hold_input(&self, until: Hold);

    /// Drops the input that was not sent yet, because the user closed the tab.
    /// It stays dropped when the tab comes back.
    fn drop_input(&self);

    /// Waits until what was written is on its way, and a session that was told
    /// to end has heard it, but not after `end`. False when something is left.
    fn flush(&self, end: Instant) -> bool;

    /// Returns the unwrapped logical line containing `line`, if available.
    fn logical_line(&self, line: usize) -> Option<LogicalLine>;

    /// Says whether the window shows this session: only then is its screen
    /// kept current where that costs something.
    fn set_shown(&self, shown: bool);

    /// Where the window says how far a key is, for a tab that is measured.
    fn times(&self) -> Option<&crate::slow_record::Times> {
        None
    }

    /// Makes [`Self::user_input_seq`] and [`Self::program_status`] those of
    /// this moment. It may wait, so the thread that draws does not call it.
    fn sync_state(&self) -> io::Result<()>;

    /// False while the screen is one from before the session was hidden, and
    /// changed since. A click must not act on it.
    fn is_current(&self) -> bool;

    /// Controlled two-phase loop paste (bracketed paste only; no 35 ms blind
    /// Enter, no `Ctrl+S` draft stashing, no Backspace clearing of whitespace).
    /// Fails closed with `Unsupported` until implemented.
    fn loop_paste_only(&self, _text: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "two-phase loop paste not implemented",
        ))
    }

    /// Submits one `\r` only after the caller has re-verified foreground
    /// identity, verbatim paste, and input state under the per-tab lock.
    /// Fails closed with `Unsupported` until implemented.
    fn loop_submit_enter_if_locked(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "two-phase loop enter not implemented",
        ))
    }

    /// Sends programmatic delivery bytes (e.g. `msg.send` / `deliver::Direct`)
    /// under the shared per-tab delivery lock, never buffering as human
    /// `WriteUser` or bumping `user_input_seq` / `half_written`.
    fn write_delivery_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        self.write_user(bytes)
    }

    /// Whether the user's last keystroke left a half-written line (fail-closed `true`).
    fn user_half_written(&self) -> bool {
        true
    }
}

/// In-process [`SessionTransport`] backed directly by a local [`Terminal`].
#[derive(Clone)]
pub struct InProcessTransport {
    terminal: Arc<Terminal>,
    user_input_seq: Arc<AtomicU64>,
    /// The user's last key was not an Enter.
    half_written: Arc<AtomicBool>,
    /// The input behind a [`SessionTransport::hold_input`] that goes on.
    held: Arc<Mutex<Option<VecDeque<Later>>>>,
    #[cfg(test)]
    after_control_paste_hook: Arc<Mutex<Option<AfterControlPasteHook>>>,
}

#[cfg(test)]
type AfterControlPasteHook = Box<dyn FnOnce() + Send>;
type Later = Box<dyn FnOnce(&InProcessTransport) -> io::Result<()> + Send>;

impl InProcessTransport {
    pub fn new(terminal: Terminal) -> Self {
        Self::from_arc(Arc::new(terminal))
    }

    pub fn from_arc(terminal: Arc<Terminal>) -> Self {
        Self {
            terminal,
            user_input_seq: Arc::default(),
            half_written: Arc::default(),
            held: Arc::default(),
            #[cfg(test)]
            after_control_paste_hook: Arc::default(),
        }
    }

    pub fn terminal(&self) -> &Arc<Terminal> {
        &self.terminal
    }

    #[cfg(test)]
    pub(crate) fn set_test_after_control_paste_hook(&self, hook: Option<Box<dyn FnOnce() + Send>>) {
        *self
            .after_control_paste_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Controlled two-phase loop paste guarded at the actual `master.write()`
    /// boundary against `expected_job = (pgid, leader_born_us)` and an optional
    /// lock-free scheduler stop token.
    pub fn loop_paste_guarded_with_stop(
        &self,
        text: &str,
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
    ) -> io::Result<GuardWriteOutcome> {
        self.loop_paste_guarded_with_auth(text, expected_job, timeout, stop_flag, None)
    }

    pub fn loop_paste_guarded_with_auth(
        &self,
        text: &str,
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
        auth_guard: Option<crate::terminal::AuthEpochGuard>,
    ) -> io::Result<GuardWriteOutcome> {
        if text.is_empty() {
            return Ok(GuardWriteOutcome::Complete);
        }
        if !self.terminal.bracketed_paste_enabled() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "bracketed paste mode is disabled",
            ));
        }
        let bytes = input::paste(text, true);
        self.terminal
            .write_loop_guarded(&bytes, expected_job, timeout, stop_flag, auth_guard)
    }

    /// Submits one `\r` guarded at the actual `master.write()` boundary against
    /// `expected_job = (pgid, leader_born_us)` and an optional lock-free
    /// scheduler stop token.
    pub fn loop_submit_enter_guarded_with_stop(
        &self,
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
    ) -> io::Result<GuardWriteOutcome> {
        self.loop_submit_enter_guarded_with_auth(expected_job, timeout, stop_flag, None)
    }

    pub fn loop_submit_enter_guarded_with_auth(
        &self,
        expected_job: (i32, u64),
        timeout: Duration,
        stop_flag: Option<Arc<AtomicBool>>,
        auth_guard: Option<crate::terminal::AuthEpochGuard>,
    ) -> io::Result<GuardWriteOutcome> {
        self.terminal
            .write_loop_guarded(b"\r", expected_job, timeout, stop_flag, auth_guard)
    }
}

impl InProcessTransport {
    /// Ends the program for a stop of all tabs, see
    /// [`Terminal::terminate_within`].
    pub(crate) fn terminate_within(&self, grace: std::time::Duration) {
        self.terminal.terminate_within(grace);
    }

    /// Runs it now, or behind the input that waits.
    fn in_turn(&self, later: Later) -> io::Result<()> {
        {
            let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(held) = &mut *held {
                held.push_back(later);
                return Ok(());
            }
        }
        later(self)
    }

    /// Records one accepted non-empty human `WriteUser` request immediately
    /// when buffered under the per-tab loop delivery lock, keeping
    /// `user_input_seq` contracts accurate before lock release.
    pub(crate) fn record_buffered_user_input_seq(&self) {
        self.user_input_seq.fetch_add(1, Ordering::AcqRel);
    }

    /// Replays one previously buffered (already `user_input_seq`-counted)
    /// human input batch into the PTY FIFO (using its bounded `EVFILT_WRITE`
    /// replay reserve on temporary `WouldBlock`) while preserving per-batch
    /// `half_written` tracking and avoiding duplicate sequence increments.
    pub(crate) fn write_buffered_user_replay(&self, bytes: &[u8]) -> io::Result<()> {
        self.terminal.write_reserved_replay_user(bytes)?;
        let status = self.terminal.program_status();
        if status.is_none_or(|status| status.state != State::Blocked) {
            let half = half_written_after(self.half_written.load(Ordering::Acquire), bytes);
            self.half_written.store(half, Ordering::Release);
        }
        Ok(())
    }

    fn write_user_now(&self, bytes: &[u8]) -> io::Result<()> {
        self.terminal.write_user(bytes)?;
        let status = self.terminal.program_status();
        if status.is_none_or(|status| status.state != State::Blocked) {
            let half = half_written_after(self.half_written.load(Ordering::Acquire), bytes);
            self.half_written.store(half, Ordering::Release);
        }
        if !bytes.is_empty() {
            self.user_input_seq.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    fn write_now(&self, bytes: &[u8]) -> io::Result<()> {
        self.terminal.write(bytes)?;
        let status = self.terminal.program_status();
        if status.is_none_or(|status| status.state != State::Blocked) {
            let half = half_written_after(self.half_written.load(Ordering::Acquire), bytes);
            self.half_written.store(half, Ordering::Release);
        }
        if !bytes.is_empty() {
            self.user_input_seq.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    fn write_later(&self, steps: Steps) -> io::Result<()> {
        let terminal = Arc::downgrade(&self.terminal);
        let typed = Arc::clone(&self.user_input_seq);
        std::thread::Builder::new()
            .name("rusterm-write-later".into())
            .spawn(move || {
                for (pause, bytes) in steps {
                    std::thread::sleep(pause);
                    let Some(terminal) = terminal.upgrade() else {
                        return;
                    };
                    if terminal.write(&bytes).is_err() {
                        return;
                    }
                    typed.fetch_add(u64::from(!bytes.is_empty()), Ordering::AcqRel);
                }
            })?;
        Ok(())
    }

    fn checked_now(&self, make: MakeSteps, done: SentDone) -> io::Result<()> {
        let now = Now {
            screen: self.terminal.snapshot(),
            exit: self.terminal.exit_status(),
            status: self.terminal.program_status(),
            typed: self.user_input_seq(),
        };
        let mut steps = make(&now);
        let typed = !steps.is_empty();
        // Later writes of the caller stay behind what needs no pause.
        let at_once = steps.iter().take_while(|(pause, _)| pause.is_zero());
        let later = steps.split_off(at_once.count());
        let mut written = steps
            .iter()
            .try_for_each(|(_, bytes)| self.write_now(bytes));
        if written.is_ok() && !later.is_empty() {
            written = self.write_later(later);
        }
        if typed && now.screen.scroll_offset > 0 {
            self.scroll_to_bottom();
        }
        done(typed && written.is_ok());
        written
    }
}

impl SessionTransport for InProcessTransport {
    fn write_user(&self, bytes: &[u8]) -> io::Result<()> {
        let bytes = bytes.to_vec();
        self.in_turn(Box::new(move |to| to.write_user_now(&bytes)))
    }

    fn write_wheel(&self, bytes: &[u8]) -> io::Result<()> {
        let bytes = bytes.to_vec();
        self.in_turn(Box::new(move |to| {
            let half = to.half_written.load(Ordering::Acquire);
            let written = to.write_now(&bytes);
            to.half_written.store(half, Ordering::Release);
            written
        }))
    }

    fn send_control_input(&self, text: &str, submit: bool) -> io::Result<()> {
        if text.is_empty() {
            if submit {
                self.terminal.write(b"\r")?;
            }
            return Ok(());
        }
        let bracketed = self.terminal.bracketed_paste_enabled();
        let bytes = input::paste(text, bracketed);
        self.terminal.write(&bytes)?;
        #[cfg(test)]
        {
            let hook = self
                .after_control_paste_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if submit {
            let weak = Arc::downgrade(&self.terminal);
            let _ = std::thread::Builder::new()
                .name("rusterm-control-submit".into())
                .spawn(move || {
                    std::thread::sleep(CONTROL_SUBMIT_DELAY);
                    if let Some(terminal) = weak.upgrade() {
                        let _ = terminal.write(b"\r");
                    }
                });
        }
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16, _cell_w: u16, _cell_h: u16) -> io::Result<()> {
        self.terminal.resize(cols, rows)
    }

    fn scroll(&self, delta_lines: i32) {
        self.terminal.scroll(delta_lines);
    }

    fn scroll_to_bottom(&self) {
        self.terminal.scroll_to_bottom();
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        self.terminal.snapshot()
    }

    fn fresh_snapshot(&self) -> io::Result<Arc<Snapshot>> {
        Ok(self.terminal.snapshot())
    }

    fn tail_lines(&self, max_lines: usize) -> Vec<String> {
        self.terminal.tail_lines(max_lines)
    }

    fn text_between(&self, start: Position, end: Position) -> String {
        self.terminal.text_between(start, end)
    }

    fn copy_between(&self, start: Position, end: Position, done: CopyDone) {
        done(Some(self.terminal.text_between(start, end)));
    }

    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        (self.terminal.exit_status(), self.terminal.program_status())
    }

    fn acknowledge_status(&self) {
        self.terminal.acknowledge_status();
    }

    fn prompt(&self) -> Prompt {
        self.terminal.prompt()
    }

    fn type_at_prompt(&self, line: &str) -> io::Result<Prompt> {
        let typed = self.terminal.type_at_prompt(line);
        if typed == Prompt::Ready {
            self.user_input_seq.fetch_add(1, Ordering::AcqRel);
        }
        Ok(typed)
    }

    fn pid(&self) -> Option<u32> {
        Some(self.terminal.pid())
    }

    fn terminate(&self) {
        self.terminal.terminate();
    }

    fn wait(&self) {
        self.terminal.wait();
    }

    fn user_input_seq(&self) -> u64 {
        self.user_input_seq.load(Ordering::Acquire)
    }

    fn search(&self, query: &str, done: SearchDone) {
        done(Some(self.terminal.search(query)));
    }

    fn scroll_to_match(&self, query: &str, found: SearchMatch) -> Option<SearchMatch> {
        self.terminal.scroll_to_match(query, found)
    }

    fn clear_scrollback(&self) -> bool {
        self.terminal.clear_scrollback();
        true
    }

    fn follow_match(&self, query: &str, found: SearchMatch, done: FollowDone) {
        done(self.scroll_to_match(query, found));
    }

    fn clear_later(&self, done: ClearDone) {
        done(self.clear_scrollback());
    }

    fn write_checked(&self, _size: usize, make: MakeSteps, done: SentDone) -> io::Result<()> {
        self.in_turn(Box::new(move |to| to.checked_now(make, done)))
    }

    fn deliver(&self, message: Message) -> Answer {
        let mut tab = Direct {
            to: self,
            half_written: self.half_written.load(Ordering::Acquire),
        };
        try_now(&mut tab, &message)
    }

    fn hold_input(&self, until: Hold) {
        let hold: Later = Box::new(move |to| {
            until(&|| to.terminal.exit_status().is_some());
            Ok(())
        });
        {
            let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(held) = &mut *held {
                held.push_back(hold);
                return;
            }
            *held = Some(VecDeque::from([hold]));
        }
        let to = self.clone();
        let run = move || loop {
            let next = {
                let mut held = to.held.lock().unwrap_or_else(PoisonError::into_inner);
                let next = held.as_mut().and_then(VecDeque::pop_front);
                if next.is_none() {
                    *held = None;
                }
                next
            };
            let Some(next) = next else { return };
            let _ = next(&to);
        };
        let thread = std::thread::Builder::new().name("rusterm-held-input".into());
        if thread.spawn(run).is_err() {
            *self.held.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    /// Only what waits behind a copy was not sent.
    fn drop_input(&self) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = &mut *held {
            held.clear();
        }
    }

    fn flush(&self, _end: Instant) -> bool {
        true
    }

    fn logical_line(&self, line: usize) -> Option<LogicalLine> {
        self.terminal.logical_line(line)
    }

    fn set_shown(&self, _shown: bool) {}

    fn sync_state(&self) -> io::Result<()> {
        Ok(())
    }

    fn is_current(&self) -> bool {
        true
    }

    fn loop_paste_only(&self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if !self.terminal.bracketed_paste_enabled() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "bracketed paste mode is disabled",
            ));
        }
        let bytes = input::paste(text, true);
        self.terminal.write(&bytes)
    }

    fn loop_submit_enter_if_locked(&self) -> io::Result<()> {
        self.terminal.write(b"\r")
    }

    fn write_delivery_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        self.terminal.write(bytes)
    }

    fn user_half_written(&self) -> bool {
        self.half_written.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Alone;
    use crate::terminal::SpawnOptions;

    fn spawn_cat_transport() -> InProcessTransport {
        let mut opts = SpawnOptions::new("/bin/cat", "/tmp");
        opts.alone();
        let terminal = Terminal::spawn(opts, || {}).expect("spawn isolated /bin/cat");
        InProcessTransport::new(terminal)
    }

    fn spawn_bracketed_cat_transport() -> InProcessTransport {
        let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
            .args(["-c", "printf '\\033[?2004h'; exec /bin/cat"]);
        opts.alone();
        let terminal = Terminal::spawn(opts, || {}).expect("spawn bracketed /bin/cat");
        let transport = InProcessTransport::new(terminal);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !transport.terminal().bracketed_paste_enabled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            transport.terminal().bracketed_paste_enabled(),
            "test fixture must enable bracketed paste mode"
        );
        transport
    }

    #[test]
    fn in_process_two_phase_loop_paste_and_enter_do_not_blind_submit_or_bump_user_seq() {
        let transport = spawn_bracketed_cat_transport();
        let seq_before = transport.user_input_seq();

        transport
            .loop_paste_only("hello loop")
            .expect("loop_paste_only implemented");
        assert_eq!(
            transport.user_input_seq(),
            seq_before,
            "loop_paste_only must not increment user_input_seq"
        );

        transport
            .loop_submit_enter_if_locked()
            .expect("loop_submit_enter_if_locked implemented");
        assert_eq!(
            transport.user_input_seq(),
            seq_before,
            "loop_submit_enter_if_locked must not increment user_input_seq"
        );
        transport.terminate();
    }

    #[test]
    fn in_process_user_half_written_tracks_incomplete_and_submitted_lines() {
        let transport = spawn_cat_transport();
        assert!(
            !transport.user_half_written(),
            "fresh terminal must not report half_written"
        );

        transport.write_user(b"abc").expect("write partial");
        assert!(transport.user_half_written());

        // Whitespace-only input must remain untouched (never auto-cleared) and tracked.
        transport.write_user(b"\r").expect("submit");
        assert!(!transport.user_half_written());

        transport.write_user(b"   ").expect("whitespace draft");
        assert!(transport.user_half_written());
        transport.terminate();
    }
}
