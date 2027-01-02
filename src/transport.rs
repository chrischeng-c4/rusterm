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
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::deliver::{half_written_after, try_now, Answer, Direct, Message};
use crate::input;
use crate::terminal::{
    ExitStatus, LogicalLine, Position, ProgramStatus, Prompt, SearchMatch, Snapshot, State,
    Terminal,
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

    /// Monotonic counter of keys and pastes typed by the user. Unlike
    /// [`Self::user_input_seq`], resume lines typed by Rusterm
    /// (`type_untouched` / `type_at_prompt`), control input, mouse wheel, and
    /// delivered messages never increment it.
    fn user_keys(&self) -> u64;

    /// Per-session turn-boundary timestamps for background-work handover (#567).
    fn turn_marks(&self) -> crate::turn_over::TurnMarks;

    /// Counts a user-initiated write that went through [`Self::write_checked`]
    /// (such as a paste or key combo from `Live::send_checked`).
    fn note_user_key(&self);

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

    /// What the user typed last through this window, for checking whether the
    /// input box shows it yet.
    fn last_keys(&self) -> crate::last_keys::LastKeys;
}

/// In-process [`SessionTransport`] backed directly by a local [`Terminal`].
#[derive(Clone)]
pub struct InProcessTransport {
    terminal: Arc<Terminal>,
    user_input_seq: Arc<AtomicU64>,
    user_keys: Arc<AtomicU64>,
    /// The user's last key was not an Enter.
    half_written: Arc<AtomicBool>,
    /// What was typed last through this transport.
    last_keys: Arc<Mutex<crate::last_keys::LastKeys>>,
    /// The input behind a [`SessionTransport::hold_input`] that goes on.
    held: Arc<(Mutex<Held>, Condvar)>,
    turn_marks: crate::turn_over::TurnMarks,
    #[cfg(test)]
    before_in_turn_runs: InTurnGate,
    #[cfg(test)]
    hold_spawn_hook: HoldSpawnHook,
}

#[cfg(test)]
type InTurnGate = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
#[cfg(test)]
type HoldSpawnHook = Arc<Mutex<Option<Box<dyn FnOnce() -> io::Result<()> + Send>>>>;

#[derive(Default)]
struct Held {
    /// Writes that passed the empty-queue check and are running outside the
    /// lock. Holds wait for these to finish before starting.
    running: usize,
    /// `Some` while a hold is active or queued. Holds and later writes wait
    /// here in FIFO order.
    queue: Option<VecDeque<Later>>,
}

type Later = Box<dyn FnOnce(&InProcessTransport) -> io::Result<()> + Send>;

impl InProcessTransport {
    pub fn new(terminal: Terminal) -> Self {
        Self::from_arc(Arc::new(terminal))
    }

    pub fn from_arc(terminal: Arc<Terminal>) -> Self {
        Self {
            terminal,
            user_input_seq: Arc::default(),
            user_keys: Arc::default(),
            half_written: Arc::default(),
            last_keys: Arc::default(),
            held: Arc::default(),
            turn_marks: crate::turn_over::TurnMarks::new(),
            #[cfg(test)]
            before_in_turn_runs: Arc::default(),
            #[cfg(test)]
            hold_spawn_hook: Arc::default(),
        }
    }

    pub fn terminal(&self) -> &Arc<Terminal> {
        &self.terminal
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
            let (lock, _) = &*self.held;
            let mut held = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(queue) = &mut held.queue {
                queue.push_back(later);
                return Ok(());
            }
            held.running += 1;
        }
        struct Running<'a>(&'a (Mutex<Held>, Condvar));
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                let (lock, cv) = self.0;
                let mut held = lock.lock().unwrap_or_else(PoisonError::into_inner);
                held.running -= 1;
                if held.running == 0 && held.queue.is_some() {
                    cv.notify_all();
                }
            }
        }
        let _running = Running(&self.held);
        #[cfg(test)]
        if let Some(gate) = self
            .before_in_turn_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            gate();
        }
        later(self)
    }

    fn drain_held(&self) {
        let (lock, cv) = &*self.held;
        loop {
            let next = {
                let mut held = lock.lock().unwrap_or_else(PoisonError::into_inner);
                while held.running > 0 {
                    held = cv.wait(held).unwrap_or_else(PoisonError::into_inner);
                }
                let next = held.queue.as_mut().and_then(VecDeque::pop_front);
                if next.is_none() {
                    held.queue = None;
                }
                next
            };
            let Some(next) = next else { return };
            let _ = next(self);
        }
    }

    fn write_now(&self, bytes: &[u8]) -> io::Result<()> {
        self.terminal.write(bytes)?;
        let status = self.terminal.program_status();
        let blocked = status.is_some_and(|status| status.state == State::Blocked);
        if !blocked {
            let half = half_written_after(self.half_written.load(Ordering::Acquire), bytes);
            self.half_written.store(half, Ordering::Release);
        }
        let mut last = self
            .last_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        last.note(bytes, Instant::now());
        if blocked {
            last.no_text(bytes);
        }
        drop(last);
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

    fn deliver_now(&self, message: Message) -> Answer {
        let has_handover = message.guard.handover.is_some();
        let write = |bytes: &[u8]| self.write_now(bytes);
        let keys_are_drawn = || {
            self.last_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .are_drawn();
        };
        let last_keys = self
            .last_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut tab = Direct {
            to: self,
            half_written: self.half_written.load(Ordering::Acquire),
            last_keys,
            keys_are_drawn: Some(&keys_are_drawn),
            write: &write,
        };
        if message.guard.has_check() {
            let now = Now {
                screen: self.terminal.snapshot(),
                exit: self.terminal.exit_status(),
                status: self.terminal.program_status(),
                typed: self.user_input_seq(),
            };
            if let Some(why) = message.guard.may_write(&now) {
                return Answer::Not {
                    why,
                    stashed: false,
                };
            }
        }
        let answer = try_now(&mut tab, &message);
        if !has_handover
            && (matches!(answer, Answer::Sent(_)) || crate::msg_queue::is_unclear_delivery(answer))
        {
            self.turn_marks.note_enter(crate::turn_over::now_ns());
        }
        answer
    }
}

impl SessionTransport for InProcessTransport {
    fn write_user(&self, bytes: &[u8]) -> io::Result<()> {
        let bytes = bytes.to_vec();
        self.in_turn(Box::new(move |to| {
            let nonempty = !bytes.is_empty();
            if crate::turn_over::has_enter(&bytes) {
                to.turn_marks.note_enter(crate::turn_over::now_ns());
            }
            let written = to.write_now(&bytes);
            if written.is_ok() && nonempty {
                to.user_keys.fetch_add(1, Ordering::AcqRel);
            }
            written
        }))
    }

    fn write_wheel(&self, bytes: &[u8]) -> io::Result<()> {
        let bytes = bytes.to_vec();
        self.in_turn(Box::new(move |to| {
            let half = to.half_written.load(Ordering::Acquire);
            let written = to.write_now(&bytes);
            to.half_written.store(half, Ordering::Release);
            to.last_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .no_text(&bytes);
            written
        }))
    }

    fn send_control_input(&self, text: &str, submit: bool) -> io::Result<()> {
        if submit || crate::turn_over::has_enter(text.as_bytes()) {
            self.turn_marks.note_enter(crate::turn_over::now_ns());
        }
        if text.is_empty() {
            if submit {
                self.terminal.write(b"\r")?;
            }
            return Ok(());
        }
        let bracketed = self.terminal.bracketed_paste_enabled();
        let bytes = input::paste(text, bracketed);
        self.terminal.write(&bytes)?;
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
            self.last_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .are_drawn();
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

    fn user_keys(&self) -> u64 {
        self.user_keys.load(Ordering::Acquire)
    }

    fn turn_marks(&self) -> crate::turn_over::TurnMarks {
        self.turn_marks.clone()
    }

    fn note_user_key(&self) {
        self.user_keys.fetch_add(1, Ordering::AcqRel);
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
        let marks = self.turn_marks.clone();
        let make = Box::new(move |now: &Now| {
            let steps = make(now);
            if steps.iter().any(|(_, b)| crate::turn_over::has_enter(b)) {
                marks.note_enter(crate::turn_over::now_ns());
            }
            steps
        });
        self.in_turn(Box::new(move |to| to.checked_now(make, done)))
    }

    fn deliver(&self, message: Message) -> Answer {
        if message.guard.has_check() {
            // Serialize guarded background handover through hold_input (#570) so
            // no admitted write or concurrent user input can land between the
            // final sign check and the first written byte.
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let this = self.clone();
            self.hold_input(Box::new(move |_| {
                let answer = this.deliver_now(message);
                let _ = tx.send(answer);
            }));
            return rx.recv().unwrap_or(Answer::Not {
                why: crate::deliver::Why::Ended,
                stashed: false,
            });
        }
        self.deliver_now(message)
    }

    fn hold_input(&self, until: Hold) {
        let hold: Later = Box::new(move |to| {
            until(&|| to.terminal.exit_status().is_some());
            Ok(())
        });
        {
            let (lock, _) = &*self.held;
            let mut held = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(queue) = &mut held.queue {
                queue.push_back(hold);
                return;
            }
            held.queue = Some(VecDeque::from([hold]));
        }
        let to = self.clone();
        let run = move || to.drain_held();
        let thread = std::thread::Builder::new().name("rusterm-held-input".into());
        #[cfg(test)]
        let spawned = if let Some(hook) = self
            .hold_spawn_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            hook()
        } else {
            thread.spawn(run).map(|_| ())
        };
        #[cfg(not(test))]
        let spawned = thread.spawn(run).map(|_| ());
        if spawned.is_err() {
            // Do not discard holds or acknowledged keys; drain them in order.
            self.drain_held();
        }
    }

    /// Only what waits behind a copy was not sent.
    fn drop_input(&self) {
        let (lock, cv) = &*self.held;
        let mut held = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(queue) = &mut held.queue {
            queue.clear();
            cv.notify_all();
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

    fn last_keys(&self) -> crate::last_keys::LastKeys {
        self.last_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Alone;
    use crate::terminal::SpawnOptions;
    use std::sync::mpsc;

    fn cat_transport() -> InProcessTransport {
        let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
            .args(["-c", "stty raw -echo; printf '\\033[?2004h'; exec cat -v"]);
        opts.alone();
        let term = Terminal::spawn(opts, || {}).unwrap();
        let transport = InProcessTransport::new(term);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !transport.terminal().bracketed_paste_enabled() {
            assert!(Instant::now() < deadline, "bracketed paste never turned on");
            std::thread::sleep(Duration::from_millis(10));
        }
        transport
    }

    fn wait_for_text(transport: &InProcessTransport, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let text = transport.tail_lines(20).join("");
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?}; saw {text:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn in_turn_write_paused_after_queue_check_finishes_before_hold_starts() {
        let transport = cat_transport();
        let (at_gate_tx, at_gate_rx) = mpsc::channel();
        let (release_write_tx, release_write_rx) = mpsc::channel();
        *transport
            .before_in_turn_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            let _ = at_gate_tx.send(());
            let _ = release_write_rx.recv();
        }));

        let writer_transport = transport.clone();
        let writer = std::thread::spawn(move || writer_transport.write_user(b"k"));
        at_gate_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("write passed queue check and paused at gate");

        let (hold_started_tx, hold_started_rx) = mpsc::channel();
        let (release_enter_tx, release_enter_rx) = mpsc::channel();
        let hold_transport = transport.clone();
        transport.hold_input(Box::new(move |_| {
            let _ = hold_started_tx.send(());
            hold_transport.send_control_input("line", false).unwrap();
            let _ = release_enter_rx.recv();
            hold_transport.send_control_input("", true).unwrap();
        }));

        let started_early = hold_started_rx
            .recv_timeout(Duration::from_millis(150))
            .is_ok();
        let _ = release_write_tx.send(());
        writer.join().unwrap().unwrap();
        if !started_early {
            hold_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("hold starts after paused write finishes");
        }
        let _ = release_enter_tx.send(());

        let text = wait_for_text(&transport, "^M");
        transport.terminate();
        transport.wait();
        assert!(
            !started_early,
            "hold started while a write admitted before it was still running; output: {text:?}"
        );
        assert!(
            text.contains("k^[[200~line^[[201~^M"),
            "expected paused write k before paste and Enter; got {text:?}"
        );
    }

    #[test]
    fn failed_hold_spawn_writes_acknowledged_keys_in_order() {
        let transport = cat_transport();
        let (in_spawn_tx, in_spawn_rx) = mpsc::channel();
        let (release_spawn_tx, release_spawn_rx) = mpsc::channel();
        *transport
            .hold_spawn_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(move || {
            let _ = in_spawn_tx.send(());
            let _ = release_spawn_rx.recv();
            Err(io::Error::other("no thread"))
        }));

        let hold_transport = transport.clone();
        let write_h = transport.clone();
        let caller = std::thread::spawn(move || {
            hold_transport.hold_input(Box::new(move |_| {
                write_h.terminal().write(b"H").unwrap();
            }));
        });

        in_spawn_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("spawn hook entered with hold queued");
        assert!(transport.write_user(b"a").is_ok());
        assert!(transport.write_user(b"b").is_ok());
        let _ = release_spawn_tx.send(());
        caller.join().unwrap();

        let text = wait_for_text(&transport, "b");
        transport.terminate();
        transport.wait();
        assert!(
            text.contains("Hab"),
            "expected hold and acknowledged keys in order (Hab); got {text:?}"
        );
    }

    #[test]
    fn guarded_deliver_waits_for_rustermd_hold_and_rechecks_new_turn() {
        let transport = cat_transport();
        let (hold_entered_tx, hold_entered_rx) = mpsc::channel();
        let (release_hold_tx, release_hold_rx) = mpsc::channel();
        transport.hold_input(Box::new(move |_| {
            let _ = hold_entered_tx.send(());
            let _ = release_hold_rx.recv();
        }));
        hold_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("hold is active");

        let new_turn = Arc::new(AtomicBool::new(false));
        let new_turn_in = Arc::clone(&new_turn);
        let msg = Message {
            text: "SHOULD_NOT_SEND".into(),
            paste: false,
            call: crate::control::Call::default(),
            came: Instant::now(),
            whom: crate::deliver::For::Claude,
            met: crate::deliver::Met::default(),
            guard: crate::deliver::TurnGuard {
                empty_only: true,
                before_send: Some(Arc::new(move |_| {
                    new_turn_in
                        .load(Ordering::Acquire)
                        .then_some(crate::deliver::Why::Working)
                })),
                handover: None,
            },
        };
        let deliver_transport = transport.clone();
        let handle = std::thread::spawn(move || deliver_transport.deliver(msg));
        // Wait until deliver is queued behind the active hold.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let len = transport
                .held
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .queue
                .as_ref()
                .map_or(0, VecDeque::len);
            if len >= 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "deliver never queued behind hold"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // New turn begins while hold is active.
        new_turn.store(true, Ordering::Release);
        let _ = release_hold_tx.send(());

        let answer = handle.join().unwrap();
        let text = transport.tail_lines(20).join("");
        transport.terminate();
        transport.wait();
        assert_eq!(
            answer,
            Answer::Not {
                why: crate::deliver::Why::Working,
                stashed: false,
            }
        );
        assert!(
            !text.contains("SHOULD_NOT_SEND"),
            "guarded deliver must not write after new turn during hold: {text:?}"
        );
    }

    #[test]
    fn ordinary_deliver_waits_behind_hold_input() {
        let transport = cat_transport();
        let (in_hold_tx, in_hold_rx) = mpsc::channel();
        let (release_hold_tx, release_hold_rx) = mpsc::channel();
        let hold_transport = transport.clone();
        hold_transport.hold_input(Box::new(move |_| {
            let _ = in_hold_tx.send(());
            let _ = release_hold_rx.recv();
        }));
        in_hold_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let deliver_transport = transport.clone();
        let handle = std::thread::spawn(move || {
            let msg = Message {
                text: "AFTER_HOLD".to_owned(),
                paste: false,
                call: crate::control::Call::default(),
                came: Instant::now(),
                whom: crate::deliver::For::Anyone,
                met: crate::deliver::Met::default(),
                guard: crate::deliver::TurnGuard::default(),
            };
            deliver_transport.deliver(msg)
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let queued = transport
                .held
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .queue
                .as_ref()
                .is_some_and(|q| !q.is_empty());
            if queued {
                break;
            }
            if handle.is_finished() {
                let _ = release_hold_tx.send(());
                let _ = handle.join();
                transport.terminate();
                transport.wait();
                panic!("ordinary deliver bypassed hold_input");
            }
            assert!(
                Instant::now() < deadline,
                "ordinary deliver never queued behind hold_input"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let _ = release_hold_tx.send(());
        let answer = handle.join().unwrap();
        assert_eq!(answer, Answer::Sent(crate::deliver::Draft::None));
        wait_for_text(&transport, "AFTER_HOLD");
        transport.terminate();
        transport.wait();
    }
}
