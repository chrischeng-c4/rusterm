//! What changes a tab of `rustermd`: keys, pastes, sizes, scrolling. The
//! window puts it in a queue for each tab, and a worker sends one after the
//! other. See `docs/window-and-rustermd.md`.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::daemon::{DaemonRequest, DaemonResponse};
use crate::daemon_client::{DaemonClient, CLIENT_IO_TIMEOUT};
use crate::deliver::agent::{self, Agent};
use crate::deliver::{self, asks, half_written_after, try_now, Answer, Message, Tab};
use crate::last_keys::LastKeys;
use crate::live::SessionId;
use crate::names::CLI;
use crate::slow_record::lock;
use crate::terminal::{Prompt, SearchMatch, INPUT_LIMIT};
use crate::transport::{ClearDone, FollowDone, Hold, MakeSteps, Now, SentDone, Steps};

/// How long a worker stays without work, so that not every key starts one.
const LINGER: Duration = Duration::from_secs(2);
/// After this long the log says that input waits.
const WAITS_LONG: Duration = Duration::from_secs(5);
/// Why input is lost, for the log.
const CLOSED: &str = "the tab was closed";

/// One change, in the order in which the window took it.
pub(crate) enum Change {
    /// Bytes of the user. Each stays a write of its own: a program tells a
    /// paste from an Enter by that.
    Write(Vec<u8>),
    /// The same, but it does not make a half written line: a key while the
    /// program waits for an answer, or the wheel.
    Unmarked(Vec<u8>),
    Control {
        text: String,
        submit: bool,
    },
    Size(u16, u16, u16, u16),
    Scroll(i32),
    ToBottom,
    ToMatch {
        query: String,
        found: SearchMatch,
        done: FollowDone,
    },
    Clear(ClearDone),
    Acknowledge,
    AtPrompt(PromptLine),
    /// Typed as the tab is when it is this one's turn. `bytes` is about how
    /// many that will be.
    Checked {
        bytes: usize,
        make: MakeSteps,
        done: SentDone,
    },
    /// Human-originated input that re-checks live terminal modes and writes
    /// through the real `WriteUser` channel (seq, half_written, held FIFO).
    UserChecked {
        bytes: usize,
        make: MakeSteps,
        done: SentDone,
    },
    /// Explicit human-clicked command execution (`Live::run_shown`) sent as one
    /// atomic guard-protected `WriteHumanCommandSteps` RPC when supported.
    /// Never buffers behind a busy delivery lock and never falls back to
    /// `WriteUser` / `UserChecked` / `WriteCheckedSteps`.
    HumanCommand {
        bytes: usize,
        make: MakeSteps,
        done: SentDone,
    },
    /// A message of another tab, for a program with an input box.
    Message {
        message: Message,
        reply: SyncSender<Answer>,
    },
    Hold(Hold),
}

/// A line that is typed only at an empty prompt, for a caller that waits.
pub(crate) struct PromptLine {
    line: String,
    reply: SyncSender<io::Result<Prompt>>,
    /// The caller went away before it was sent.
    dropped: Arc<AtomicBool>,
}

impl Change {
    fn bytes(&self) -> usize {
        match self {
            Self::Write(bytes) | Self::Unmarked(bytes) => bytes.len(),
            Self::Control { text, .. } => text.len(),
            Self::Checked { bytes, .. }
            | Self::UserChecked { bytes, .. }
            | Self::HumanCommand { bytes, .. } => *bytes,
            Self::Message { message, .. } => message.text.len(),
            _ => 0,
        }
    }

    /// Whether it types, or waits so that something can be typed.
    fn is_input(&self) -> bool {
        matches!(
            self,
            Self::Write(_)
                | Self::Unmarked(_)
                | Self::Control { .. }
                | Self::AtPrompt(_)
                | Self::Checked { .. }
                | Self::UserChecked { .. }
                | Self::HumanCommand { .. }
                | Self::Message { .. }
                | Self::Hold(_)
        )
    }

    /// Whether it changes the screen without output of the program, which is
    /// what `rustermd` tells.
    fn moves(&self) -> bool {
        !matches!(
            self,
            Self::Write(_)
                | Self::Unmarked(_)
                | Self::Control { .. }
                | Self::Acknowledge
                | Self::Hold(_)
        )
    }

    /// How many writes of the user `rustermd` counts for it.
    fn writes(&self) -> u64 {
        match self {
            Self::Write(bytes) | Self::Unmarked(bytes) => u64::from(!bytes.is_empty()),
            // Not known yet, and the tab may not count as untouched.
            Self::Checked { .. }
            | Self::UserChecked { .. }
            | Self::HumanCommand { .. }
            | Self::Message { .. } => 1,
            _ => 0,
        }
    }

    /// Makes this change part of the one before it, where only the result of
    /// both counts.
    fn joins(&self, last: Option<&mut Self>) -> bool {
        match (last, self) {
            (Some(Self::Size(a, b, c, d)), &Self::Size(cols, rows, width, height)) => {
                (*a, *b, *c, *d) = (cols, rows, width, height);
                true
            }
            (Some(Self::Scroll(before)), &Self::Scroll(more))
                if before.signum() == more.signum() =>
            {
                *before = before.saturating_add(more);
                true
            }
            (Some(Self::Acknowledge), Self::Acknowledge)
            | (Some(Self::ToBottom), Self::ToBottom) => true,
            _ => false,
        }
    }
}

/// What the owner of a queue hears of it.
pub(crate) trait Heard: Send + Sync {
    /// Own writes were taken, before any is sent.
    fn starts(&self, writes: u64);
    /// A change is done or given up. `typed` for a prompt line that counts,
    /// `look` when the tab is another one now and `rustermd` does not say so.
    fn ends(&self, typed: bool, look: bool);
    /// Input will not be typed: about how many bytes, and why.
    fn lost(&self, bytes: usize, why: &str);
}

#[derive(Default)]
struct Waiting {
    changes: VecDeque<Change>,
    bytes: usize,
    running: bool,
    /// The worker has taken a change that is not done.
    busy: bool,
    closed: bool,
}

struct Shared {
    client: Arc<DaemonClient>,
    id: SessionId,
    waiting: Mutex<Waiting>,
    changed: Condvar,
    /// As `closed`, for a request that waits for its answer.
    stop: AtomicBool,
    /// The user's last key was not an Enter.
    half_written: AtomicBool,
    /// Only the worker writes it.
    last_keys: Mutex<LastKeys>,
    /// How often [`Queue::drop_input`] was called.
    drops: AtomicU64,
    heard: Arc<dyn Heard>,
}

pub(crate) struct Queue(Arc<Shared>);

impl Queue {
    pub(crate) fn new(client: &Arc<DaemonClient>, id: SessionId, heard: Arc<dyn Heard>) -> Self {
        Self(Arc::new(Shared {
            client: Arc::clone(client),
            id,
            waiting: Mutex::default(),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            half_written: AtomicBool::new(false),
            last_keys: Mutex::default(),
            drops: AtomicU64::new(0),
            heard,
        }))
    }

    /// Takes a change and returns at once. The errors are those of a terminal
    /// that takes no input.
    pub(crate) fn put(&self, change: Change) -> io::Result<()> {
        let shared = &self.0;
        let mut waiting = lock(&shared.waiting);
        if waiting.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if waiting.bytes + change.bytes() > INPUT_LIMIT {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if change.joins(waiting.changes.back_mut()) {
            return Ok(());
        }
        if !waiting.running {
            let worker = Arc::clone(shared);
            thread::Builder::new()
                .name("tab-input".into())
                .spawn(move || worker.run())?;
            waiting.running = true;
        }
        waiting.bytes += change.bytes();
        shared.heard.starts(change.writes());
        waiting.changes.push_back(change);
        drop(waiting);
        shared.changed.notify_all();
        Ok(())
    }

    /// Types `line` at an empty prompt, behind what waits already. Waits for
    /// the answer, so the thread that draws does not call it.
    pub(crate) fn type_at_prompt(&self, line: &str) -> io::Result<Prompt> {
        let (reply, answer) = sync_channel(1);
        let dropped = Arc::new(AtomicBool::new(false));
        self.put(Change::AtPrompt(PromptLine {
            line: line.to_owned(),
            reply,
            dropped: Arc::clone(&dropped),
        }))?;
        answer.recv_timeout(CLIENT_IO_TIMEOUT).unwrap_or_else(|_| {
            dropped.store(true, Ordering::Release);
            Err(io::ErrorKind::TimedOut.into())
        })
    }

    /// Drops the input that is not sent yet, also what the worker is about to
    /// send. Sizes and scrolling stay.
    pub(crate) fn drop_input(&self) {
        let shared = &self.0;
        let mut waiting = lock(&shared.waiting);
        shared.drops.fetch_add(1, Ordering::AcqRel);
        let dropped = shared.drop_where(&mut waiting, Change::is_input);
        drop(waiting);
        shared.changed.notify_all();
        shared.tell_lost(0, &dropped, CLOSED);
    }

    /// Drops what waits, and ends the tab in `rustermd`.
    pub(crate) fn close(&self) {
        let shared = &self.0;
        let mut waiting = lock(&shared.waiting);
        if waiting.closed {
            return;
        }
        waiting.closed = true;
        shared.stop.store(true, Ordering::Release);
        let dropped = shared.drop_where(&mut waiting, |_| true);
        let start = !waiting.running;
        waiting.running = true;
        drop(waiting);
        shared.tell_lost(0, &dropped, CLOSED);
        drop(dropped);
        if start {
            let worker = Arc::clone(shared);
            let started = thread::Builder::new()
                .name("tab-input".into())
                .spawn(move || worker.run());
            // Without a thread the tab stays in rustermd, as with one gone.
            if started.is_err() {
                lock(&shared.waiting).running = false;
            }
        }
        shared.changed.notify_all();
    }

    /// Waits until everything is sent, also the end of a tab that closes, but
    /// not after `end`. False when something is left.
    pub(crate) fn flush(&self, end: Instant) -> bool {
        let mut waiting = lock(&self.0.waiting);
        let closes = || self.0.stop.load(Ordering::Acquire);
        while waiting.busy || !waiting.changes.is_empty() || (waiting.running && closes()) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            waiting = self
                .0
                .changed
                .wait_timeout(waiting, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

#[cfg(test)]
impl Queue {
    pub(crate) fn half_written(&self) -> bool {
        self.0.half_written.load(Ordering::Acquire)
    }

    pub(crate) fn last_keys_drawn_for_test(&self, before: &str) -> crate::last_keys::Drawn {
        lock(&self.0.last_keys).drawn(before)
    }
}

impl Drop for Queue {
    /// The worker sends the rest and ends.
    fn drop(&mut self) {
        lock(&self.0.waiting).closed = true;
        self.0.changed.notify_all();
    }
}

enum HumanCommandOutcome {
    Sent,
    Skipped,
    RefusedZero(String),
}

/// How far the worker is with a change.
#[derive(Default)]
struct Course {
    /// The writes that rustermd has counted, as far as it is known.
    counted: Option<u64>,
    /// [`Shared::drops`] when the worker took the change.
    drops: u64,
    /// The bytes of the change that did not arrive.
    left: usize,
    /// A write needs a new look before it is repeated, so it is not.
    once: bool,
    /// The shell of the tab, as the last look heard it.
    shell: Option<u32>,
}

impl Shared {
    fn drop_where(&self, waiting: &mut Waiting, which: impl Fn(&Change) -> bool) -> Vec<Change> {
        let all = std::mem::take(&mut waiting.changes);
        let (dropped, stay): (Vec<_>, Vec<_>) = all.into_iter().partition(which);
        waiting.changes = stay.into();
        for change in &dropped {
            waiting.bytes = waiting.bytes.saturating_sub(change.bytes());
            self.heard.ends(false, true);
        }
        dropped
    }

    /// `left` is what one more change did not bring to the tab.
    fn tell_lost(&self, left: usize, dropped: &[Change], why: &str) {
        let bytes = left + dropped.iter().map(Change::bytes).sum::<usize>();
        if bytes > 0 {
            self.heard.lost(bytes, why);
        }
    }

    /// The tab was closed since the worker took the change.
    fn given_up(&self, course: &Course) -> bool {
        self.stop.load(Ordering::Acquire) || self.drops.load(Ordering::Acquire) != course.drops
    }

    fn run(&self) {
        let mut course = Course::default();
        loop {
            let change = {
                let mut waiting = lock(&self.waiting);
                waiting.busy = false;
                self.changed.notify_all();
                loop {
                    if let Some(change) = waiting.changes.pop_front() {
                        waiting.busy = true;
                        course.drops = self.drops.load(Ordering::Acquire);
                        break change;
                    }
                    if waiting.closed {
                        drop(waiting);
                        if self.stop.load(Ordering::Acquire) {
                            if let Err(error) = self.client.close_session(self.id) {
                                eprintln!(
                                    "{CLI}: the tab {} was not closed in {}: {error}",
                                    self.id,
                                    crate::names::daemon!()
                                );
                            }
                            lock(&self.waiting).running = false;
                            self.changed.notify_all();
                        }
                        return;
                    }
                    let (now, wait) = self
                        .changed
                        .wait_timeout(waiting, LINGER)
                        .unwrap_or_else(PoisonError::into_inner);
                    waiting = now;
                    if wait.timed_out() && waiting.changes.is_empty() && !waiting.closed {
                        waiting.running = false;
                        return;
                    }
                }
            };
            let bytes = change.bytes();
            let (moves, input) = (change.moves(), change.is_input());
            course.left = if input { bytes } else { 0 };
            course.once = matches!(change, Change::Message { .. });
            let (sent, typed) = self.carry_out(change, &mut course);
            let dropped = {
                let mut waiting = lock(&self.waiting);
                waiting.bytes = waiting.bytes.saturating_sub(bytes);
                match &sent {
                    // What was typed for a rustermd that is gone is not kept
                    // for another one.
                    Err(error) if crate::window_transport::daemon_gone(error) => {
                        self.drop_where(&mut waiting, Change::is_input)
                    }
                    // Without this part the rest is another command, and its
                    // Enter would run it. After a drop, what waits now is new.
                    Err(_) if input && !self.given_up(&course) => {
                        self.drop_where(&mut waiting, Change::is_input)
                    }
                    _ => Vec::new(),
                }
            };
            if let Err(error) = &sent {
                let why = if self.given_up(&course) {
                    CLOSED.to_owned()
                } else {
                    error.to_string()
                };
                self.tell_lost(course.left, &dropped, &why);
            }
            drop(dropped);
            self.heard.ends(typed, moves || sent.is_err());
        }
    }

    fn carry_out(&self, change: Change, course: &mut Course) -> (io::Result<()>, bool) {
        let id = self.id;
        let sent = match change {
            Change::Write(bytes) => self.write(&bytes, course),
            Change::Unmarked(bytes) => {
                let half = self.half_written.load(Ordering::Acquire);
                let sent = self.write(&bytes, course);
                self.half_written.store(half, Ordering::Release);
                lock(&self.last_keys).no_text(&bytes);
                sent
            }
            Change::Checked { make, done, .. } => {
                let typed = self.write_checked(make, course);
                done(matches!(typed, Ok(true)));
                typed.map(|_| ())
            }
            Change::UserChecked { make, done, .. } => {
                let typed = self.write_user_checked(make, course);
                done(matches!(typed, Ok(true)));
                typed.map(|_| ())
            }
            Change::HumanCommand { make, done, .. } => {
                match self.write_human_command(make, course) {
                    Ok(HumanCommandOutcome::Sent) => {
                        done(true);
                        return (Ok(()), false);
                    }
                    Ok(HumanCommandOutcome::Skipped) => {
                        done(false);
                        return (Ok(()), false);
                    }
                    Ok(HumanCommandOutcome::RefusedZero(msg)) => {
                        done(false);
                        self.tell_lost(course.left, &[], &msg);
                        return (Ok(()), false);
                    }
                    Err(err) => {
                        done(false);
                        return (Err(err), false);
                    }
                }
            }
            Change::Message { message, reply } => {
                // Honor original Call cancellation before any RPC.
                if message.call.is_gone() {
                    let _ = reply.send(Answer::Not {
                        why: deliver::Why::Gone,
                        stashed: false,
                    });
                    return (Ok(()), false);
                }
                // Preflight with real `look(course)` so #335 Snapshot(forms=["runs"]),
                // exit checks, `met` program identity, and safety rules run before
                // committing to an atomic `DeliverMessage` RPC.
                let now = match self.look(course) {
                    Ok(now) => now,
                    Err(_) => {
                        let _ = reply.send(Answer::Not {
                            why: deliver::Why::NoAnswer,
                            stashed: false,
                        });
                        return (Ok(()), false);
                    }
                };
                if now.exit.is_some() {
                    let _ = reply.send(Answer::Not {
                        why: deliver::Why::Ended,
                        stashed: false,
                    });
                    return (Ok(()), false);
                }
                deliver::meet(&message.met, &now);
                let half_written = self.half_written.load(Ordering::Acquire);
                if matches!(
                    message.whom,
                    deliver::For::Claude | deliver::For::ClaudeKeys { .. }
                ) && !now.is_claude_code()
                {
                    let _ = reply.send(Answer::Not {
                        why: deliver::Why::NoBox,
                        stashed: false,
                    });
                    return (Ok(()), false);
                }
                let has_app = now.status.as_ref().is_some_and(|s| s.app.is_some());
                let is_plain_shell = !has_app && message.whom == deliver::For::Anyone;
                if half_written && !now.is_claude_code() && !is_plain_shell {
                    let _ = reply.send(Answer::Not {
                        why: deliver::Why::HalfWritten,
                        stashed: false,
                    });
                    return (Ok(()), false);
                }
                let info = match self.client.hello(crate::daemon::DAEMON_PROTOCOL_VERSION) {
                    Ok(info) => info,
                    // Never treat I/O, disconnect, or protocol errors as an older daemon.
                    Err(_) => {
                        let _ = reply.send(Answer::Not {
                            why: deliver::Why::NoAnswer,
                            stashed: false,
                        });
                        return (Ok(()), false);
                    }
                };
                match (info.supports_atomic_delivery, info.supports_delivery_auth) {
                    (true, true) => {
                        if message.call.is_gone() {
                            let _ = reply.send(Answer::Not {
                                why: deliver::Why::Gone,
                                stashed: false,
                            });
                            return (Ok(()), false);
                        }
                        let answer =
                            match self
                                .client
                                .deliver_message_checked(id, &message, Some(now.typed))
                            {
                                Ok(reply_info) => {
                                    crate::daemon_client::answer_from_delivery_reply(reply_info)
                                }
                                Err(_) => Answer::Not {
                                    why: deliver::Why::Unknown,
                                    stashed: false,
                                },
                            };
                        let _ = reply.send(answer);
                        return (Ok(()), false);
                    }
                    (false, false) => {
                        // Legacy daemon without `supports_atomic_delivery` or
                        // `supports_delivery_auth`: keep old `InTurn` path.
                        // The sender hears of a loss, so the log does not.
                        course.left = 0;
                        let mut tab = InTurn {
                            shared: self,
                            course,
                            lost: Ok(()),
                        };
                        let answer = try_now(&mut tab, &message);
                        let lost = tab.lost;
                        let _ = reply.send(answer);
                        lost
                    }
                    // Mixed/incompatible daemon version: fail closed with 0 writes,
                    // no retry, and no fallback to legacy `WriteUser`.
                    _ => {
                        let _ = reply.send(Answer::Not {
                            why: deliver::Why::NoAnswer,
                            stashed: false,
                        });
                        return (Ok(()), false);
                    }
                }
            }
            Change::Hold(until) => {
                until(&|| self.given_up(course));
                Ok(())
            }
            Change::Control { text, submit } => {
                // It is not among the writes of the user.
                self.send(
                    &DaemonRequest::SendControlInput { id, text, submit },
                    course,
                )
            }
            Change::Size(cols, rows, cell_w, cell_h) => {
                let size = DaemonRequest::Resize {
                    id,
                    cols,
                    rows,
                    cell_w,
                    cell_h,
                };
                let sent = self.ask_again(&size);
                if let Err(error) = &sent {
                    eprintln!("{CLI}: cannot resize the terminal: {error}");
                }
                sent
            }
            Change::Scroll(delta_lines) => self.ask(&DaemonRequest::Scroll { id, delta_lines }),
            Change::ToBottom => self.ask_again(&DaemonRequest::ScrollToBottom { id }),
            Change::Acknowledge => self.ask_again(&DaemonRequest::AcknowledgeStatus { id }),
            Change::ToMatch { query, found, done } => {
                let now = self.client.scroll_to_match(id, &query, found);
                let sent = now.as_ref().map(|_| ()).map_err(|e| e.kind().into());
                done(now.ok().flatten());
                sent
            }
            Change::Clear(done) => {
                let cleared = self.client.clear_scrollback(id);
                let sent = cleared.as_ref().map(|_| ()).map_err(|e| e.kind().into());
                done(cleared.unwrap_or(false));
                sent
            }
            Change::AtPrompt(asked) => {
                if asked.dropped.load(Ordering::Acquire) {
                    return (Ok(()), false);
                }
                let typed = self.client.type_at_prompt(id, &asked.line);
                // An answer that was lost may mean that it was typed.
                let refused = matches!(typed, Ok(prompt) if prompt != Prompt::Ready);
                course.counted = None;
                if matches!(typed, Ok(Prompt::Ready)) {
                    self.half_written.store(false, Ordering::Release);
                    lock(&self.last_keys).are_drawn();
                }
                let _ = asked.reply.send(typed);
                return (Ok(()), !refused);
            }
        };
        (sent, false)
    }

    fn write_all(&self, steps: Steps, course: &mut Course) -> io::Result<()> {
        course.left = steps.iter().map(|(_, bytes)| bytes.len()).sum();
        steps.into_iter().try_for_each(|(pause, bytes)| {
            self.pause(pause, course)?;
            self.write(&bytes, course)?;
            course.left -= bytes.len();
            Ok(())
        })
    }

    /// Looks at the tab, and types what `make` says of it at once. The count
    /// of the writes is asked last, so little can come in between.
    fn write_checked(&self, make: MakeSteps, course: &mut Course) -> io::Result<bool> {
        let now = self.look(course)?;
        // Closed meanwhile: `make` does not hear of a text that is not typed.
        self.pause(Duration::ZERO, course)?;
        let steps = make(&now);
        if steps.is_empty() {
            return Ok(false);
        }
        let last = steps.last().map(|(_, bytes)| bytes.clone());
        let info = self.client.hello(crate::daemon::DAEMON_PROTOCOL_VERSION)?;
        match (info.supports_atomic_delivery, info.supports_delivery_auth) {
            (true, true) => self.client.write_checked_steps(self.id, &steps)?,
            (false, false) => self.write_all(steps, course)?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "incompatible daemon version for WriteCheckedSteps",
                ));
            }
        }
        if let Some(last) = last.filter(|_| asks(&now)) {
            lock(&self.last_keys).no_text(&last);
        }
        if now.screen.scroll_offset > 0 {
            let _ = self.ask_again(&DaemonRequest::ScrollToBottom { id: self.id });
        }
        Ok(true)
    }

    /// Human-originated variant of [`Self::write_checked`]: re-checks live
    /// terminal modes via `look`/`make` and writes via `WriteUser` so
    /// `user_input_seq`, `half_written`, and daemon held-lock FIFO replay apply.
    fn write_user_checked(&self, make: MakeSteps, course: &mut Course) -> io::Result<bool> {
        let now = self.look(course)?;
        // Closed meanwhile: `make` does not hear of a text that is not typed.
        self.pause(Duration::ZERO, course)?;
        let steps = make(&now);
        if steps.is_empty() {
            return Ok(false);
        }
        let last = steps.last().map(|(_, bytes)| bytes.clone());
        let blocked = now
            .status
            .as_ref()
            .is_some_and(|s| s.state == crate::terminal::State::Blocked);
        if blocked {
            // Match `Change::Unmarked`: answering an active OSC Blocked prompt
            // preserves `half_written` (even if a step fails mid-way) and keeps
            // `last_keys` consistent without clearing or fabricating a half-line.
            let prev_half = self.half_written.load(Ordering::Acquire);
            course.left = steps.iter().map(|(_, bytes)| bytes.len()).sum();
            steps.into_iter().try_for_each(|(pause, bytes)| {
                self.pause(pause, course)?;
                let sent = self.write(&bytes, course);
                self.half_written.store(prev_half, Ordering::Release);
                lock(&self.last_keys).no_text(&bytes);
                sent?;
                course.left -= bytes.len();
                Ok::<(), io::Error>(())
            })?;
        } else {
            self.write_all(steps, course)?;
            if let Some(last) = last.filter(|_| asks(&now)) {
                lock(&self.last_keys).no_text(&last);
            }
        }
        if now.screen.scroll_offset > 0 {
            let _ = self.ask_again(&DaemonRequest::ScrollToBottom { id: self.id });
        }
        Ok(true)
    }

    /// Explicit human-clicked command (`Live::run_shown`): checks
    /// `HelloInfo.supports_human_command_steps` before dispatch, re-checks
    /// cancellation (`given_up`) right before sending, and sends one atomic
    /// `WriteHumanCommandSteps` RPC. Clean zero-step refusals (legacy daemon
    /// or busy/validation error) return `RefusedZero` so already-queued
    /// ordinary human keys stay intact; partial/disconnect failures return
    /// `Err` for conservative handling without retry or fallback.
    fn write_human_command(
        &self,
        make: MakeSteps,
        course: &mut Course,
    ) -> io::Result<HumanCommandOutcome> {
        let now = self.look(course)?;
        // Closed meanwhile: `make` does not hear of a text that is not typed.
        self.pause(Duration::ZERO, course)?;
        let steps = make(&now);
        if steps.is_empty() {
            return Ok(HumanCommandOutcome::Skipped);
        }
        let info = self.client.hello(crate::daemon::DAEMON_PROTOCOL_VERSION)?;
        // Re-check queue cancellation/close right after capability Hello so a
        // command dropped while Hello was in flight dispatches nothing.
        self.pause(Duration::ZERO, course)?;
        if !info.supports_human_command_steps {
            return Ok(HumanCommandOutcome::RefusedZero(
                "daemon does not support WriteHumanCommandSteps".into(),
            ));
        }
        // Invalidate cached `counted` BEFORE dispatch so any lost reply,
        // partial write, or disconnect forces the next ordinary write to
        // re-query live daemon `user_input_seq` instead of mistaking this
        // command's seq increment for its own acknowledgement.
        course.counted = None;
        match self.client.write_human_command_steps(self.id, &steps)? {
            crate::daemon_client::HumanCommandWriteOutcome::RefusedZero(msg) => {
                Ok(HumanCommandOutcome::RefusedZero(msg))
            }
            crate::daemon_client::HumanCommandWriteOutcome::Sent => {
                course.left = 0;
                let now_at = Instant::now();
                let blocked = now
                    .status
                    .as_ref()
                    .is_some_and(|s| s.state == crate::terminal::State::Blocked);
                if blocked {
                    let prev_half = self.half_written.load(Ordering::Acquire);
                    let mut keys = lock(&self.last_keys);
                    for (_, bytes) in &steps {
                        keys.note(bytes, now_at);
                        keys.no_text(bytes);
                    }
                    drop(keys);
                    self.half_written.store(prev_half, Ordering::Release);
                } else {
                    let mut half = self.half_written.load(Ordering::Acquire);
                    let mut keys = lock(&self.last_keys);
                    for (_, bytes) in &steps {
                        half = half_written_after(half, bytes);
                        keys.note(bytes, now_at);
                    }
                    if let Some((_, last)) = steps.last().filter(|_| asks(&now)) {
                        keys.no_text(last);
                    }
                    drop(keys);
                    self.half_written.store(half, Ordering::Release);
                }
                if now.screen.scroll_offset > 0 {
                    let _ = self.ask_again(&DaemonRequest::ScrollToBottom { id: self.id });
                }
                Ok(HumanCommandOutcome::Sent)
            }
        }
    }

    fn look(&self, course: &mut Course) -> io::Result<Now> {
        let odd = || io::Error::from(io::ErrorKind::InvalidData);
        let id = self.id;
        let DaemonResponse::Snapshot { snapshot } =
            self.answer(&DaemonRequest::screen_of(id), course)?
        else {
            return Err(odd());
        };
        let DaemonResponse::ProgramStatus(state) =
            self.answer(&DaemonRequest::ProgramStatus { id }, course)?
        else {
            return Err(odd());
        };
        course.counted = Some(state.user_input_seq);
        course.shell = state.pid;
        Ok(Now {
            screen: Arc::new(snapshot),
            exit: state.exit,
            status: state.status,
            typed: state.user_input_seq,
        })
    }

    /// Sleeps, but not in a tab that closes.
    fn pause(&self, pause: Duration, course: &Course) -> io::Result<()> {
        let end = Instant::now() + pause;
        let mut waiting = lock(&self.waiting);
        loop {
            if self.given_up(course) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            waiting = self
                .changed
                .wait_timeout(waiting, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Asks once, however long the answer takes.
    fn ask(&self, request: &DaemonRequest) -> io::Result<()> {
        self.wait_for(request, &|_| false).map(|_| ())
    }

    /// Sends input, unless the tab was closed before. What is on its way
    /// cannot be taken back, so its answer is waited for.
    fn send(&self, request: &DaemonRequest, course: &Course) -> io::Result<()> {
        if self.given_up(course) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let left = Cell::new(false);
        let sent = self.wait_for(request, &|on_its_way| {
            left.set(on_its_way);
            !on_its_way && self.given_up(course)
        });
        match sent {
            // A tab that closes for good does not wait for the answer.
            Err(error) if left.get() && error.kind() == io::ErrorKind::Interrupted => {
                Err(deliver::on_its_way())
            }
            sent => sent.map(|_| ()),
        }
    }

    /// The answer to a question that changes nothing, so it may be asked
    /// twice.
    fn answer(&self, request: &DaemonRequest, course: &Course) -> io::Result<DaemonResponse> {
        let ask = || self.wait_for(request, &|_| self.given_up(course));
        match ask() {
            Err(error) if crate::window_transport::daemon_gone(&error) => ask(),
            answer => answer,
        }
    }

    fn wait_for(
        &self,
        request: &DaemonRequest,
        give_up: &dyn Fn(bool) -> bool,
    ) -> io::Result<DaemonResponse> {
        let start = Instant::now();
        let mut said = false;
        self.client.ask_patiently(request, &mut |on_its_way| {
            if !said && start.elapsed() > WAITS_LONG {
                said = true;
                eprintln!(
                    "{CLI}: input of the tab {} waits for {}",
                    self.id,
                    crate::names::daemon!()
                );
            }
            // Asked first, so that it hears how far the request is.
            give_up(on_its_way) || self.stop.load(Ordering::Acquire)
        })
    }

    /// [`Self::ask`] for a request that does no harm twice.
    fn ask_again(&self, request: &DaemonRequest) -> io::Result<()> {
        match self.ask(request) {
            Err(error) if crate::window_transport::daemon_gone(&error) => self.ask(request),
            sent => sent,
        }
    }

    /// Sends one write of the user, once.
    fn write(&self, bytes: &[u8], course: &mut Course) -> io::Result<()> {
        let request = DaemonClient::write_request(self.id, bytes);
        let count = || {
            self.client
                .program_status(self.id)
                .map(|s| s.user_input_seq)
        };
        if course.counted.is_none() {
            course.counted = count().ok();
        }
        let mut sent = self.send(&request, course);
        if let (Err(error), Some(before)) = (&sent, course.counted) {
            // The connection broke. It has ended at the other side too, so
            // what rustermd got of it is carried out by now.
            if crate::window_transport::daemon_gone(error) {
                match count() {
                    Ok(now) if now == before && !course.once => {
                        sent = self.send(&request, course);
                    }
                    Ok(now) if now == before + 1 => sent = Ok(()),
                    // A message is over then. Or another client typed too:
                    // nobody knows, and a key that is missing is better than a
                    // command that runs twice.
                    Ok(_) => sent = Err(io::ErrorKind::Other.into()),
                    Err(_) => {}
                }
            }
        }
        if sent.is_ok() {
            let half = half_written_after(self.half_written.load(Ordering::Acquire), bytes);
            self.half_written.store(half, Ordering::Release);
            lock(&self.last_keys).note(bytes, Instant::now());
        }
        course.counted = match (&sent, course.counted) {
            (Ok(()), Some(before)) => Some(before + u64::from(!bytes.is_empty())),
            _ => None,
        };
        sent
    }
}

/// The tab while a message has its turn.
struct InTurn<'a> {
    shared: &'a Shared,
    course: &'a mut Course,
    /// The first write that failed. What waits behind it is dropped then.
    lost: io::Result<()>,
}

impl Tab for InTurn<'_> {
    fn look(&mut self) -> io::Result<Now> {
        self.shared.look(self.course)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let sent = self.shared.write(bytes, self.course);
        if let (Err(error), Ok(())) = (&sent, &self.lost) {
            self.lost = Err(error.kind().into());
        }
        sent
    }

    fn pause(&mut self, pause: Duration) -> io::Result<()> {
        self.shared.pause(pause, self.course)
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn half_written(&self) -> bool {
        self.shared.half_written.load(Ordering::Acquire)
    }

    fn last_keys(&self) -> LastKeys {
        lock(&self.shared.last_keys).clone()
    }

    fn keys_are_drawn(&mut self) {
        lock(&self.shared.last_keys).are_drawn();
    }

    fn at_prompt(&mut self) -> bool {
        let id = self.shared.id;
        let asked = self
            .shared
            .answer(&DaemonRequest::PromptState { id }, self.course);
        matches!(asked, Ok(DaemonResponse::Prompt { prompt }) if prompt == Prompt::Ready)
    }

    fn to_bottom(&mut self) {
        let id = self.shared.id;
        let _ = self.shared.ask_again(&DaemonRequest::ScrollToBottom { id });
    }

    fn in_front(&mut self) -> Option<&'static Agent> {
        // Asked for by the look before: no request of its own, and one that
        // fails or is given up ends the message there.
        agent::in_front(self.agents(), self.course.shell)
    }
    fn wrapped(&mut self) -> bool {
        agent::wrapped(self.agents(), self.course.shell)
    }
    fn front_job(&mut self) -> Option<u32> {
        agent::front_job(self.course.shell)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{channel, Sender};

    use super::*;
    use crate::daemon::{DaemonServer, SpawnSessionRequest};
    use crate::terminal::SpawnOptions;

    #[derive(Default)]
    struct Told(Mutex<Vec<usize>>);

    impl Heard for Told {
        fn starts(&self, _writes: u64) {}
        fn ends(&self, _typed: bool, _look: bool) {}
        fn lost(&self, bytes: usize, _why: &str) {
            lock(&self.0).push(bytes);
        }
    }

    /// A queue whose worker waits until the sender is used or gone.
    fn held(
        name: &str,
    ) -> (
        DaemonServer,
        Arc<DaemonClient>,
        Arc<Told>,
        Queue,
        Sender<()>,
    ) {
        let path =
            std::path::PathBuf::from(format!("/tmp/rt-in-{}-{name}.sock", std::process::id()));
        let server = DaemonServer::start(&path).unwrap();
        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let options = SpawnOptions::new("/bin/cat", "/");
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;
        let told = Arc::<Told>::default();
        let queue = Queue::new(&client, id, Arc::clone(&told) as Arc<dyn Heard>);
        let (go, wait) = channel::<()>();
        let hold: Hold = Box::new(move |stop| {
            while !stop()
                && wait.recv_timeout(Duration::from_millis(5))
                    == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {}
        });
        queue.put(Change::Hold(hold)).unwrap();
        (server, client, told, queue, go)
    }

    fn end() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    /// A `rustermd` that is late with one answer: it gets the write of this
    /// number and carries it out, and its answer stays here.
    fn late_with(
        write: usize,
        real: &std::path::Path,
        path: &std::path::Path,
        stop: Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let real = real.to_owned();
        let writes = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            let mut workers = Vec::new();
            let outer_deadline = Instant::now() + Duration::from_secs(25);
            while !stop.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(server) = UnixStream::connect(&real) else {
                            break;
                        };
                        client.set_nonblocking(false).unwrap();
                        server.set_nonblocking(false).unwrap();
                        let _ = client.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                        let _ = server.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = server.set_write_timeout(Some(Duration::from_secs(2)));
                        let writes = Arc::clone(&writes);
                        let stop_w = Arc::clone(&stop);
                        workers.push(thread::spawn(move || {
                            let mut requests = BufReader::new(client.try_clone().unwrap());
                            let mut answers = BufReader::new(server.try_clone().unwrap());
                            let (mut client, mut server) = (client, server);
                            let (mut request, mut answer) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                request.clear();
                                answer.clear();
                                match requests.read_line(&mut request) {
                                    Ok(0) => return,
                                    Ok(_) => {}
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => return,
                                }
                                if server.write_all(request.as_bytes()).is_err() {
                                    return;
                                }
                                let got_answer = loop {
                                    if stop_w.load(Ordering::Acquire)
                                        || Instant::now() >= outer_deadline
                                    {
                                        return;
                                    }
                                    match answers.read_line(&mut answer) {
                                        Ok(0) => return,
                                        Ok(_) => break true,
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                            ) =>
                                        {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                };
                                if !got_answer {
                                    return;
                                }
                                let typed = request.contains(r#""op":"write_user""#);
                                if typed && writes.fetch_add(1, Ordering::SeqCst) + 1 == write {
                                    // Held until the client gives the connection up or stop fires.
                                    while !stop_w.load(Ordering::Acquire)
                                        && Instant::now() < outer_deadline
                                    {
                                        match requests.read_line(&mut request) {
                                            Ok(0) => break,
                                            Ok(_) => {}
                                            Err(e)
                                                if matches!(
                                                    e.kind(),
                                                    io::ErrorKind::WouldBlock
                                                        | io::ErrorKind::TimedOut
                                                ) =>
                                            {
                                                continue;
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                    return;
                                }
                                if request.contains(r#""op":"hello""#) {
                                    // Simulate a true legacy daemon: all three loop/delivery
                                    // capability flags are false so these tests keep exercising
                                    // the WriteUser disconnect contract.
                                    answer = answer
                                        .replace(
                                            r#""supports_atomic_delivery":true"#,
                                            r#""supports_atomic_delivery":false"#,
                                        )
                                        .replace(
                                            r#""supports_delivery_auth":true"#,
                                            r#""supports_delivery_auth":false"#,
                                        )
                                        .replace(
                                            r#""supports_loop_gate":true"#,
                                            r#""supports_loop_gate":false"#,
                                        );
                                }
                                if client.write_all(answer.as_bytes()).is_err() {
                                    return;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            stop.store(true, Ordering::Release);
            for w in workers {
                let _ = w.join();
            }
        })
    }

    /// A `rustermd` that notes each question for a screen.
    fn noting(real: &std::path::Path, path: &std::path::Path) -> Arc<Mutex<Vec<String>>> {
        let listener = UnixListener::bind(path).unwrap();
        let real = real.to_owned();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let noted = Arc::clone(&asked);
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(server) = UnixStream::connect(&real) else {
                    return;
                };
                let noted = Arc::clone(&noted);
                thread::spawn(move || {
                    let mut requests = BufReader::new(client.try_clone().unwrap());
                    let mut answers = BufReader::new(server.try_clone().unwrap());
                    let (mut client, mut server) = (client, server);
                    let (mut request, mut answer) = (String::new(), String::new());
                    while requests.read_line(&mut request).is_ok_and(|n| n > 0) {
                        if request.contains(r#""op":"snapshot""#) {
                            lock(&noted).push(request.trim().to_owned());
                        }
                        server.write_all(request.as_bytes()).unwrap();
                        if answers.read_line(&mut answer).unwrap() == 0
                            || client.write_all(answer.as_bytes()).is_err()
                        {
                            return;
                        }
                        request.clear();
                        answer.clear();
                    }
                });
            }
        });
        asked
    }

    #[test]
    fn the_queue_of_a_tab_asks_for_the_screen_in_runs() {
        let socket = |end: &str| {
            std::path::PathBuf::from(format!("/tmp/rt-in-{}-runs{end}.sock", std::process::id()))
        };
        let (real, path) = (socket("-real"), socket(""));
        let server = DaemonServer::start(&real).unwrap();
        let asked = noting(&real, &path);
        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let request = SpawnSessionRequest::from_options(
            "w".into(),
            SpawnOptions::new("/bin/cat", "/"),
            false,
        );
        let id = client.spawn_session(request).unwrap().id;
        let queue = Queue::new(&client, id, Arc::<Told>::default() as Arc<dyn Heard>);
        let (reply, _answer) = sync_channel(1);
        let message = Message {
            text: "hi".to_owned(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: Default::default(),
            met: Default::default(),
        };
        queue.put(Change::Message { message, reply }).unwrap();
        let deadline = end();
        let first = loop {
            if let Some(line) = lock(&asked).first() {
                break line.clone();
            }
            assert!(Instant::now() < deadline, "no screen is asked for");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            first,
            format!(r#"{{"op":"snapshot","id":{id},"forms":["runs"]}}"#)
        );
        queue.close();
        server.shutdown();
        let _ = std::fs::remove_file(&path);
    }

    /// The answer to a message for a shell whose tab is closed while the write
    /// of this number is on its way.
    fn closed_while_sending(name: &str, write: usize) -> (String, crate::caller::Outcome) {
        let priv_dir = PrivateSockDir::new(name);
        let real = priv_dir.dir.join("real.sock");
        let path = priv_dir.dir.join("proxy.sock");
        let server = DaemonServer::start(&real).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let proxy = late_with(write, &real, &path, Arc::clone(&stop));
        struct StopProxy {
            stop: Arc<AtomicBool>,
            handle: Option<thread::JoinHandle<()>>,
        }
        impl Drop for StopProxy {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
        let mut _proxy_guard = StopProxy {
            stop: Arc::clone(&stop),
            handle: Some(proxy),
        };
        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let hello = client
            .hello(crate::daemon::DAEMON_PROTOCOL_VERSION)
            .unwrap();
        assert!(
            !hello.supports_atomic_delivery
                && !hello.supports_delivery_auth
                && !hello.supports_loop_gate,
            "legacy proxy must advertise all capabilities false (got {hello:?})"
        );
        let mut options = SpawnOptions::new("/bin/cat", "/");
        crate::home::Alone::alone(&mut options);
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;
        let queue = Queue::new(&client, id, Arc::<Told>::default() as Arc<dyn Heard>);
        let (reply, answer) = sync_channel(1);
        let message = Message {
            text: "hi".to_owned(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: Default::default(),
            met: Default::default(),
        };
        queue.put(Change::Message { message, reply }).unwrap();
        let deadline = end();
        let sent = loop {
            let typed = server.state().get_session_info(id).unwrap().user_input_seq;
            if typed == write as u64 {
                break typed;
            }
            assert!(Instant::now() < deadline, "{typed} writes");
            thread::sleep(Duration::from_millis(5));
        };
        queue.close();
        let answer = answer.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(sent, write as u64);
        stop.store(true, Ordering::Release);
        drop(queue);
        drop(client);
        if let Some(h) = _proxy_guard.handle.take() {
            let _ = h.join();
        }
        server.shutdown();
        answer.not_sent().expect("not sent")
    }

    /// The Enter is at `rustermd` when the tab is closed for good.
    #[test]
    fn a_message_whose_enter_is_on_its_way_may_have_been_sent() {
        let (reason, outcome) = closed_while_sending("late-enter", 2);
        assert_eq!(outcome, crate::caller::Outcome::Unknown, "{reason}");
        assert!(reason.contains("may have been sent"), "{reason}");
    }

    /// The same for the text of a shell: it can have run.
    #[test]
    fn a_message_whose_text_is_on_its_way_may_have_been_sent() {
        let (reason, outcome) = closed_while_sending("late-text", 1);
        assert_eq!(outcome, crate::caller::Outcome::Unknown, "{reason}");
    }

    /// Equivalent disconnect contract for the atomic `Change::Message` path:
    /// handshake advertises `supports_atomic_delivery: true`, daemon receives
    /// exactly 1 `DeliverMessage`, proxy drops the reply -> caller gets
    /// `Why::Unknown`, zero retry, zero legacy `WriteUser` fallback, seq +0.
    #[test]
    fn window_atomic_change_message_reply_drop_returns_unknown_without_retry_or_seq_bump() {
        use std::os::unix::fs::DirBuilderExt;

        struct ProxyDirGuard {
            dir: std::path::PathBuf,
            real: std::path::PathBuf,
            path: std::path::PathBuf,
        }

        impl Drop for ProxyDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.path);
                let _ = std::fs::remove_file(&self.real);
                let _ = std::fs::remove_dir(&self.dir);
            }
        }

        struct CleanupGuard {
            queue: Option<Queue>,
            client: Option<Arc<DaemonClient>>,
            stop: Arc<AtomicBool>,
            proxy: Option<thread::JoinHandle<()>>,
            server: Option<DaemonServer>,
            dir_guard: Option<ProxyDirGuard>,
        }

        impl Drop for CleanupGuard {
            fn drop(&mut self) {
                if let Some(q) = self.queue.take() {
                    q.close();
                }
                drop(self.client.take());
                self.stop.store(true, Ordering::Release);
                if let Some(proxy) = self.proxy.take() {
                    let _ = proxy.join();
                }
                if let Some(server) = self.server.take() {
                    server.shutdown();
                }
                drop(self.dir_guard.take());
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir_guard = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = std::path::PathBuf::from(format!("/tmp/rtw-{}-{n}", std::process::id()));
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {
                        let real = dir.join("r.sock");
                        let path = dir.join("p.sock");
                        Some(ProxyDirGuard { dir, real, path })
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 proxy dir failed: {e}"),
                }
            })
            .expect("allocate unique 0700 /tmp proxy dir");
        let real = dir_guard.real.clone();
        let path = dir_guard.path.clone();
        let server = DaemonServer::start(&real).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut cleanup = CleanupGuard {
            queue: None,
            client: None,
            stop: Arc::clone(&stop),
            proxy: None,
            server: Some(server),
            dir_guard: Some(dir_guard),
        };

        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let deliver_count = Arc::new(AtomicUsize::new(0));
        let write_user_count = Arc::new(AtomicUsize::new(0));
        let dc_srv = Arc::clone(&deliver_count);
        let wuc_srv = Arc::clone(&write_user_count);
        let stop_srv = Arc::clone(&stop);
        let real_srv = real;
        let proxy = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(upstream) = UnixStream::connect(&real_srv) else {
                            continue;
                        };
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = client.set_write_timeout(Some(Duration::from_millis(50)));
                        let _ = upstream.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = upstream.set_write_timeout(Some(Duration::from_millis(50)));
                        let dc = Arc::clone(&dc_srv);
                        let wuc = Arc::clone(&wuc_srv);
                        let stop_w = Arc::clone(&stop_srv);
                        workers.push(thread::spawn(move || {
                            let mut requests = BufReader::new(client.try_clone().unwrap());
                            let mut answers = BufReader::new(upstream.try_clone().unwrap());
                            let (mut client, mut upstream) = (client, upstream);
                            let (mut request, mut answer) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) {
                                match requests.read_line(&mut request) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        if request.contains(r#""op":"write_user""#) {
                                            wuc.fetch_add(1, Ordering::AcqRel);
                                        }
                                        let is_deliver =
                                            request.contains(r#""op":"deliver_message""#);
                                        if upstream.write_all(request.as_bytes()).is_err() {
                                            break;
                                        }
                                        match answers.read_line(&mut answer) {
                                            Ok(0) => break,
                                            Ok(_) => {}
                                            Err(_) => break,
                                        }
                                        if is_deliver {
                                            dc.fetch_add(1, Ordering::AcqRel);
                                            // Drop reply after daemon received & executed DeliverMessage.
                                            break;
                                        }
                                        if client.write_all(answer.as_bytes()).is_err() {
                                            break;
                                        }
                                        request.clear();
                                        answer.clear();
                                    }
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        cleanup.proxy = Some(proxy);

        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        cleanup.client = Some(Arc::clone(&client));
        let request = SpawnSessionRequest::from_options(
            "w".into(),
            SpawnOptions::new("/bin/cat", "/"),
            false,
        );
        let id = client.spawn_session(request).unwrap().id;
        let seq_before = client.program_status(id).unwrap().user_input_seq;
        let queue = Queue::new(&client, id, Arc::<Told>::default() as Arc<dyn Heard>);
        let (reply, answer_rx) = sync_channel(1);
        let message = Message {
            text: "hi".to_owned(),
            paste: false,
            call: Default::default(),
            came: Instant::now() - Duration::from_secs(1),
            whom: Default::default(),
            met: Default::default(),
        };
        queue.put(Change::Message { message, reply }).unwrap();
        cleanup.queue = Some(queue);
        let ans = answer_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("atomic Change::Message reply");
        let seq_after = client.program_status(id).unwrap().user_input_seq;
        drop(client);
        drop(cleanup);

        assert_eq!(
            deliver_count.load(Ordering::Acquire),
            1,
            "atomic Change::Message must deliver exactly once even when reply is dropped"
        );
        assert_eq!(
            write_user_count.load(Ordering::Acquire),
            0,
            "atomic Change::Message must NOT fall back to legacy WriteUser"
        );
        assert_eq!(
            seq_after, seq_before,
            "atomic Change::Message must not bump human user_input_seq"
        );
        assert!(
            matches!(
                ans,
                Answer::Not {
                    why: deliver::Why::Unknown,
                    stashed: false
                }
            ),
            "lost reply after atomic DeliverMessage must return Why::Unknown (got {ans:?})"
        );
    }

    #[test]
    fn input_that_fails_is_told_once_with_its_size() {
        let (server, _client, told, queue, go) = held("fails");
        for bytes in [b"abc".as_slice(), b"de"] {
            queue.put(Change::Write(bytes.to_vec())).unwrap();
        }
        server.shutdown();
        drop(go);
        queue.flush(end());
        assert_eq!(*lock(&told.0), [5]);
    }

    /// Behind it another agent still takes a message.
    #[test]
    fn a_key_that_answers_a_question_does_not_make_a_half_written_line() {
        let (server, _client, _told, queue, go) = held("half");
        drop(go);
        for (change, half) in [
            (Change::Unmarked(b"y".to_vec()), false),
            (Change::Write(b"y".to_vec()), true),
            (Change::Unmarked(b"n".to_vec()), true),
            (Change::Write(b"\r".to_vec()), false),
        ] {
            queue.put(change).unwrap();
            assert!(queue.flush(end()));
            assert_eq!(queue.0.half_written.load(Ordering::Acquire), half);
        }
        server.shutdown();
    }

    /// The line was typed at an empty prompt, so nothing from before is left.
    #[test]
    fn a_line_at_an_empty_prompt_ends_what_was_typed_before() {
        use crate::last_keys::Drawn;
        let path = std::path::PathBuf::from(format!("/tmp/rt-in-{}-line.sock", std::process::id()));
        let server = DaemonServer::start(&path).unwrap();
        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let script = "stty raw -echo; printf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'; cat";
        let options = SpawnOptions::new("/bin/sh", "/").args(["-c", script]);
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;
        let queue = Queue::new(&client, id, Arc::<Told>::default() as Arc<dyn Heard>);
        lock(&queue.0.last_keys).note(b"old", Instant::now());
        while queue.type_at_prompt("claude").unwrap() != Prompt::Ready {
            assert!(Instant::now() < end(), "no prompt");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lock(&queue.0.last_keys).drawn(""), Drawn::Yes);
        server.shutdown();
    }

    #[test]
    fn dropped_input_is_told_and_later_input_goes_on() {
        let (server, client, told, queue, _go) = held("drops");
        queue.put(Change::Write(b"abc".to_vec())).unwrap();
        queue.put(Change::Size(90, 30, 8, 16)).unwrap();
        queue.drop_input();
        assert_eq!(*lock(&told.0), [3]);
        queue.put(Change::Write(b"later".to_vec())).unwrap();
        queue.flush(end());
        let size = client.snapshot(0).unwrap().size;
        assert_eq!(size.columns, 90, "only input is dropped");
        assert_eq!(client.program_status(0).unwrap().user_input_seq, 1);
        server.shutdown();
    }

    struct PrivateSockDir {
        dir: std::path::PathBuf,
        socket: std::path::PathBuf,
    }

    impl PrivateSockDir {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = (0..64)
                .find_map(|_| {
                    let n = SEQ.fetch_add(1, Ordering::Relaxed);
                    let d = std::path::PathBuf::from(format!(
                        "/tmp/rt-hi-{}-{label}-{n}",
                        std::process::id()
                    ));
                    match std::fs::DirBuilder::new().mode(0o700).create(&d) {
                        Ok(()) => Some(d),
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                        Err(e) => panic!("create 0700 test dir failed: {e}"),
                    }
                })
                .expect("allocate unique 0700 /tmp dir within 64 attempts");
            let socket = dir.join("pty.sock");
            Self { dir, socket }
        }
    }

    impl Drop for PrivateSockDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn checked_programmatic_busy_is_rejected_and_not_buffered() {
        let priv_dir = PrivateSockDir::new("checked-busy");
        let server = DaemonServer::start(&priv_dir.socket).unwrap();
        let client = Arc::new(DaemonClient::connect(&priv_dir.socket).unwrap());
        let mut options = SpawnOptions::new("/bin/cat", "/");
        crate::home::Alone::alone(&mut options);
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;

        let guard = server
            .state()
            .try_acquire_loop_delivery_lock(id)
            .expect("acquire loop delivery lock");
        let seq_before = client.program_status(id).unwrap().user_input_seq;
        let res = client.write_checked_steps(id, &[(Duration::ZERO, b"AUTO".to_vec())]);
        let seq_after = client.program_status(id).unwrap().user_input_seq;
        drop(guard);

        let after_unlock = client.tail_lines(id, 10).unwrap().join("");
        server.shutdown();

        assert!(
            res.is_err(),
            "programmatic WriteCheckedSteps while loop holds lock must be rejected"
        );
        assert_eq!(
            seq_after, seq_before,
            "rejected programmatic WriteCheckedSteps must NOT bump user_input_seq"
        );
        assert!(
            !after_unlock.contains("AUTO"),
            "rejected programmatic WriteCheckedSteps must NOT be buffered or replayed"
        );
    }

    #[test]
    fn checked_cancelled_before_send_never_reports_sent_and_writes_nothing() {
        let priv_dir = PrivateSockDir::new("checked-cancel");
        let server = DaemonServer::start(&priv_dir.socket).unwrap();
        let client = Arc::new(DaemonClient::connect(&priv_dir.socket).unwrap());
        let mut options = SpawnOptions::new("/bin/cat", "/");
        crate::home::Alone::alone(&mut options);
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;
        let told = Arc::<Told>::default();
        let queue = Queue::new(&client, id, Arc::clone(&told) as Arc<dyn Heard>);
        let (go, wait) = channel::<()>();
        let hold: Hold = Box::new(move |stop| {
            while !stop()
                && wait.recv_timeout(Duration::from_millis(5))
                    == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {}
        });
        queue.put(Change::Hold(hold)).unwrap();

        let done_flag = Arc::new(Mutex::new(None));
        let done_cb = Arc::clone(&done_flag);
        let make: MakeSteps = Box::new(|_now| vec![(Duration::ZERO, b"NEVER".to_vec())]);
        let done: SentDone = Box::new(move |ok| {
            *lock(&done_cb) = Some(ok);
        });
        queue
            .put(Change::Checked {
                bytes: 5,
                make,
                done,
            })
            .unwrap();
        queue.drop_input();
        drop(go);
        assert!(queue.flush(end()));

        let reported = *lock(&done_flag);
        let status = client.program_status(id).unwrap();
        let tail = client.tail_lines(id, 10).unwrap().join("");
        server.shutdown();

        assert_ne!(
            reported,
            Some(true),
            "cancelled Change::Checked must never report sent"
        );
        assert_eq!(status.user_input_seq, 0);
        assert!(!tail.contains("NEVER"));
    }

    fn assert_mixed_capability_rejected(label: &str, atomic: bool, auth: bool) {
        let priv_dir = PrivateSockDir::new(label);
        let real = priv_dir.dir.join("real.sock");
        let path = priv_dir.dir.join("proxy.sock");
        let server = DaemonServer::start(&real).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen_writes = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let real_bg = real.clone();
        let stop_bg = Arc::clone(&stop);
        let writes_bg = Arc::clone(&seen_writes);
        let proxy = thread::spawn(move || {
            let mut workers = Vec::new();
            let outer_deadline = Instant::now() + Duration::from_secs(15);
            while !stop_bg.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(server_conn) = UnixStream::connect(&real_bg) else {
                            break;
                        };
                        client.set_nonblocking(false).unwrap();
                        server_conn.set_nonblocking(false).unwrap();
                        let _ = client.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                        let _ = server_conn.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = server_conn.set_write_timeout(Some(Duration::from_secs(2)));
                        let stop_w = Arc::clone(&stop_bg);
                        let writes_w = Arc::clone(&writes_bg);
                        workers.push(thread::spawn(move || {
                            let mut requests = BufReader::new(client.try_clone().unwrap());
                            let mut answers = BufReader::new(server_conn.try_clone().unwrap());
                            let (mut client, mut server_conn) = (client, server_conn);
                            let (mut request, mut answer) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                request.clear();
                                answer.clear();
                                match requests.read_line(&mut request) {
                                    Ok(0) => return,
                                    Ok(_) => {}
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => return,
                                }
                                if request.contains(r#""op":"deliver_message""#)
                                    || request.contains(r#""op":"write_user""#)
                                    || request.contains(r#""op":"write_checked_steps""#)
                                    || request.contains(r#""op":"send_control_input""#)
                                {
                                    writes_w.fetch_add(1, Ordering::SeqCst);
                                }
                                if server_conn.write_all(request.as_bytes()).is_err() {
                                    return;
                                }
                                let got_answer = loop {
                                    if stop_w.load(Ordering::Acquire)
                                        || Instant::now() >= outer_deadline
                                    {
                                        return;
                                    }
                                    match answers.read_line(&mut answer) {
                                        Ok(0) => return,
                                        Ok(_) => break true,
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                            ) =>
                                        {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                };
                                if !got_answer {
                                    return;
                                }
                                if request.contains(r#""op":"hello""#) {
                                    answer = answer
                                        .replace(
                                            r#""supports_atomic_delivery":true"#,
                                            &format!(r#""supports_atomic_delivery":{atomic}"#),
                                        )
                                        .replace(
                                            r#""supports_delivery_auth":true"#,
                                            &format!(r#""supports_delivery_auth":{auth}"#),
                                        )
                                        .replace(
                                            r#""supports_loop_gate":true"#,
                                            r#""supports_loop_gate":false"#,
                                        );
                                }
                                if client.write_all(answer.as_bytes()).is_err() {
                                    return;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            stop_bg.store(true, Ordering::Release);
            for w in workers {
                let _ = w.join();
            }
        });

        struct StopProxy {
            stop: Arc<AtomicBool>,
            handle: Option<thread::JoinHandle<()>>,
        }
        impl Drop for StopProxy {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
        let mut _proxy_guard = StopProxy {
            stop: Arc::clone(&stop),
            handle: Some(proxy),
        };

        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let hello = client
            .hello(crate::daemon::DAEMON_PROTOCOL_VERSION)
            .unwrap();
        assert_eq!(hello.supports_atomic_delivery, atomic);
        assert_eq!(hello.supports_delivery_auth, auth);
        assert!(!hello.supports_loop_gate);

        let mut options = SpawnOptions::new("/bin/cat", "/");
        crate::home::Alone::alone(&mut options);
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;
        let queue = Queue::new(&client, id, Arc::<Told>::default() as Arc<dyn Heard>);
        let (reply, answer) = sync_channel(1);
        let message = Message {
            text: "hi".to_owned(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: Default::default(),
            met: Default::default(),
        };
        queue.put(Change::Message { message, reply }).unwrap();
        let got = answer.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(queue.flush(Instant::now() + Duration::from_secs(5)));

        let seq = server.state().get_session_info(id).unwrap().user_input_seq;
        let writes = seen_writes.load(Ordering::SeqCst);
        stop.store(true, Ordering::Release);
        queue.close();
        drop(queue);
        drop(client);
        if let Some(h) = _proxy_guard.handle.take() {
            let _ = h.join();
        }
        server.shutdown();

        assert!(
            matches!(
                got,
                Answer::Not {
                    why: deliver::Why::NoAnswer,
                    stashed: false
                }
            ),
            "mixed capability ({atomic}, {auth}) must fail closed with NoAnswer (got {got:?})"
        );
        assert_eq!(writes, 0, "zero deliver_message/write_user writes allowed");
        assert_eq!(seq, 0, "user_input_seq must stay 0");
    }

    #[test]
    fn change_message_rejects_mixed_capability_false_true_without_writes() {
        assert_mixed_capability_rejected("mix-ft", false, true);
    }

    #[test]
    fn change_message_rejects_mixed_capability_true_false_without_writes() {
        assert_mixed_capability_rejected("mix-tf", true, false);
    }
}
