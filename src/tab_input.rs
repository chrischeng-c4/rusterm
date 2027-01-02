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
            Self::Checked { bytes, .. } => *bytes,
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
            Self::Checked { .. } | Self::Message { .. } => 1,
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

impl Queue {
    /// Snapshot of what the user typed last through this window.
    pub(crate) fn last_keys(&self) -> LastKeys {
        lock(&self.0.last_keys).clone()
    }
}

#[cfg(test)]
impl Queue {
    pub(crate) fn half_written(&self) -> bool {
        self.0.half_written.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn waiting_len(&self) -> usize {
        lock(&self.0.waiting).changes.len()
    }
}

impl Drop for Queue {
    /// The worker sends the rest and ends.
    fn drop(&mut self) {
        lock(&self.0.waiting).closed = true;
        self.0.changed.notify_all();
    }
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
            Change::Message { message, reply } => {
                // The sender hears of a loss, so the log does not.
                course.left = 0;
                let mut tab = InTurn {
                    shared: self,
                    course,
                    lost: Ok(()),
                    wrote: false,
                    allow_transient_look: true,
                };
                // Re-check queue guard with live state and marks right when
                // this message gets its turn in the input queue.
                let answer = if message.guard.has_check() {
                    match tab.look() {
                        Ok(now) => match message.guard.may_write(&now) {
                            Some(why) => Answer::Not {
                                stage: deliver::Stage::Untouched,
                                why,
                                stashed: false,
                            },
                            None => try_now(&mut tab, &message),
                        },
                        Err(error) => {
                            let gone = self.given_up(tab.course)
                                || crate::window_transport::daemon_gone(&error);
                            if gone {
                                tab.lost = Err(error);
                                Answer::Not {
                                    stage: deliver::Stage::Untouched,
                                    why: if self.given_up(tab.course) {
                                        deliver::Why::Ended
                                    } else {
                                        deliver::Why::NoAnswer
                                    },
                                    stashed: false,
                                }
                            } else {
                                // Events table: one failed look in Untouched
                                // keeps the tab and queued user keys intact.
                                Answer::Not {
                                    stage: deliver::Stage::Untouched,
                                    why: deliver::Why::Slow,
                                    stashed: false,
                                }
                            }
                        }
                    }
                } else {
                    try_now(&mut tab, &message)
                };
                let lost = tab.lost;
                let _ = reply.send(answer);
                lost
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
        self.write_all(steps, course)?;
        if let Some(last) = last.filter(|_| asks(&now)) {
            lock(&self.last_keys).no_text(&last);
        }
        if now.screen.scroll_offset > 0 {
            let _ = self.ask_again(&DaemonRequest::ScrollToBottom { id: self.id });
        }
        Ok(true)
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
    /// True once any byte write was attempted during this turn.
    wrote: bool,
    /// Rule 1: transient `look()` errors before the first byte do not drop
    /// queued user keys or fail a guarded message.
    allow_transient_look: bool,
}

impl Tab for InTurn<'_> {
    fn look(&mut self) -> io::Result<Now> {
        match self.shared.look(self.course) {
            Ok(now) => Ok(now),
            Err(error) => {
                let gone = self.shared.given_up(self.course)
                    || crate::window_transport::daemon_gone(&error);
                // Match main's invariant: a transient look() failure never sets
                // `self.lost` and never drops queued user keys. Only a closed
                // tab / gone daemon marks the queue lost.
                if gone && self.lost.is_ok() {
                    self.lost = Err(error.kind().into());
                }
                if self.allow_transient_look && !self.wrote && !gone {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, error));
                }
                Err(error)
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.wrote = true;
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
    fn front(&mut self) -> agent::Front {
        agent::front(self.agents(), self.course.shell)
    }
    fn recipient_proc(&mut self) -> Option<deliver::ProcIdentity> {
        agent::front_proc(self.course.shell)
    }
    fn shell_proc(&mut self) -> Option<deliver::ProcIdentity> {
        self.course.shell.and_then(agent::proc_identity)
    }
    fn check_proc(&mut self, expected: deliver::ProcIdentity) -> deliver::ProcCheck {
        agent::check_front_proc(self.course.shell, expected)
    }
    fn check_shell_proc(&mut self, expected: deliver::ProcIdentity) -> deliver::ProcCheck {
        agent::check_shell_proc(self.course.shell, expected)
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
    fn late_with(write: usize, real: &std::path::Path, path: &std::path::Path) {
        let listener = UnixListener::bind(path).unwrap();
        let real = real.to_owned();
        let writes = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(server) = UnixStream::connect(&real) else {
                    return;
                };
                let writes = Arc::clone(&writes);
                thread::spawn(move || {
                    let mut requests = BufReader::new(client.try_clone().unwrap());
                    let mut answers = BufReader::new(server.try_clone().unwrap());
                    let (mut client, mut server) = (client, server);
                    let (mut request, mut answer) = (String::new(), String::new());
                    while requests.read_line(&mut request).is_ok_and(|n| n > 0) {
                        server.write_all(request.as_bytes()).unwrap();
                        if answers.read_line(&mut answer).unwrap() == 0 {
                            return;
                        }
                        let typed = request.contains(r#""op":"write_user""#);
                        if typed && writes.fetch_add(1, Ordering::SeqCst) + 1 == write {
                            // Held until the client gives the connection up.
                            let _ = requests.read_line(&mut request);
                            return;
                        }
                        if client.write_all(answer.as_bytes()).is_err() {
                            return;
                        }
                        request.clear();
                        answer.clear();
                    }
                });
            }
        });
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
            guard: Default::default(),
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
        let socket = |end: &str| {
            std::path::PathBuf::from(format!(
                "/tmp/rt-in-{}-{name}{end}.sock",
                std::process::id()
            ))
        };
        let (real, path) = (socket("-real"), socket(""));
        let server = DaemonServer::start(&real).unwrap();
        late_with(write, &real, &path);
        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let request = SpawnSessionRequest::from_options(
            "w".into(),
            SpawnOptions::new("/bin/cat", "/"),
            false,
        );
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
            guard: Default::default(),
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
        server.shutdown();
        let _ = std::fs::remove_file(&path);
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

    #[test]
    fn transient_guard_look_error_keeps_user_keys_and_retries_message() {
        let socket = |end: &str| {
            std::path::PathBuf::from(format!("/tmp/rt-in-{}-glook{end}.sock", std::process::id()))
        };
        let (real, path) = (socket("-real"), socket(""));
        let server = DaemonServer::start(&real).unwrap();
        let fail_once = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_once);
        let listener = UnixListener::bind(&path).unwrap();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let real = real.clone();
                let fail_flag = Arc::clone(&fail_flag);
                thread::spawn(move || {
                    let Ok(mut upstream) = UnixStream::connect(&real) else {
                        return;
                    };
                    let mut from_client = BufReader::new(client.try_clone().unwrap());
                    let mut from_server = BufReader::new(upstream.try_clone().unwrap());
                    let mut client = client;
                    let (mut req, mut resp) = (String::new(), String::new());
                    loop {
                        if from_client.read_line(&mut req).unwrap() == 0 {
                            return;
                        }
                        if req.contains(r#""op":"snapshot""#)
                            && fail_flag.swap(false, Ordering::AcqRel)
                        {
                            let err = "{\"ok\":false,\"error\":\"temporary read error\"}\n";
                            if client.write_all(err.as_bytes()).is_err() {
                                return;
                            }
                            req.clear();
                            continue;
                        }
                        if upstream.write_all(req.as_bytes()).is_err() {
                            return;
                        }
                        if from_server.read_line(&mut resp).unwrap() == 0
                            || client.write_all(resp.as_bytes()).is_err()
                        {
                            return;
                        }
                        req.clear();
                        resp.clear();
                    }
                });
            }
        });

        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let request = SpawnSessionRequest::from_options(
            "w".into(),
            SpawnOptions::new("/bin/cat", "/"),
            false,
        );
        let id = client.spawn_session(request).unwrap().id;
        let told = Arc::<Told>::default();
        let queue = Queue::new(&client, id, Arc::clone(&told) as Arc<dyn Heard>);

        // Force order: Hold -> guarded Message -> Write("k1") -> Write("k2").
        let (go, wait_rx) = sync_channel::<()>(1);
        queue
            .put(Change::Hold(Box::new(move |_| {
                let _ = wait_rx.recv();
            })))
            .unwrap();
        let (reply, answer_rx) = sync_channel(1);
        let message = Message {
            text: "hi".to_owned(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: Default::default(),
            met: Default::default(),
            guard: deliver::TurnGuard {
                empty_only: true,
                before_send: Some(Arc::new(|_| None)),
                handover: None,
            },
        };
        queue.put(Change::Message { message, reply }).unwrap();
        queue.put(Change::Write(b"k1".to_vec())).unwrap();
        queue.put(Change::Write(b"k2".to_vec())).unwrap();
        drop(go);

        let answer = answer_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(queue.flush(end()));
        assert_eq!(
            answer,
            Answer::Not {
                stage: deliver::Stage::Untouched,
                why: deliver::Why::Slow,
                stashed: false,
            },
            "transient guard look error must stay retryable, got {answer:?}"
        );
        assert!(
            lock(&told.0).is_empty(),
            "user keys must not be dropped: {:?}",
            *lock(&told.0)
        );
        let seq = client.program_status(id).unwrap().user_input_seq;
        assert_eq!(seq, 2, "both k1 and k2 must arrive in order");
        server.shutdown();
    }

    #[test]
    fn transient_second_snapshot_error_during_settling_preserves_key_bytes_in_order() {
        let root = std::env::temp_dir().join(format!("rt-in-2nd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let received = root.join("received.bin");
        let real = root.join("real.sock");
        let path = root.join("proxy.sock");
        let server = DaemonServer::start(&real).unwrap();

        // Fail snapshot #3 (inside settled()), not #1 (guard check) or #2 (try_now initial look).
        let snap_count = Arc::new(AtomicUsize::new(0));
        let snap_count_in = Arc::clone(&snap_count);
        let listener = UnixListener::bind(&path).unwrap();
        let real_for_listener = real.clone();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let real = real_for_listener.clone();
                let snap_count = Arc::clone(&snap_count_in);
                thread::spawn(move || {
                    let Ok(mut upstream) = UnixStream::connect(&real) else {
                        return;
                    };
                    let mut from_client = BufReader::new(client.try_clone().unwrap());
                    let mut from_server = BufReader::new(upstream.try_clone().unwrap());
                    let mut client = client;
                    let (mut req, mut resp) = (String::new(), String::new());
                    loop {
                        if from_client.read_line(&mut req).unwrap() == 0 {
                            return;
                        }
                        if req.contains(r#""op":"snapshot""#) {
                            let n = snap_count.fetch_add(1, Ordering::AcqRel) + 1;
                            if n == 3 {
                                let err = "{\"ok\":false,\"error\":\"settling snapshot failed\"}\n";
                                if client.write_all(err.as_bytes()).is_err() {
                                    return;
                                }
                                req.clear();
                                continue;
                            }
                        }
                        if upstream.write_all(req.as_bytes()).is_err() {
                            return;
                        }
                        if from_server.read_line(&mut resp).unwrap() == 0
                            || client.write_all(resp.as_bytes()).is_err()
                        {
                            return;
                        }
                        req.clear();
                        resp.clear();
                    }
                });
            }
        });

        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let edge = "─".repeat(80);
        let cases = [
            (
                "claude",
                deliver::For::Claude,
                format!(
                    "stty raw -echo; \
                     printf '\\033[?2004h  effort\\r\\n{edge}\\r\\n❯ \\0337\\r\\n{edge}\\r\\n  status\\0338'; \
                     printf '\\033]7501;state=working:app=claude-code\\007'; \
                     exec /usr/bin/tee \"$RECEIVED\""
                ),
            ),
            (
                "agy",
                deliver::For::Agent(crate::Program::Agy),
                format!(
                    "stty raw -echo; \
                     printf '\\033[?2004h{edge}\\r\\n> \\0337\\r\\n{edge}\\r\\n? for shortcuts\\0338'; \
                     printf '\\033]7501;state=working:app=antigravity\\007'; \
                     exec /usr/bin/tee \"$RECEIVED\""
                ),
            ),
        ];
        for (label, whom, script) in cases {
            let case_received = root.join(format!("received-{label}.bin"));
            let _ = std::fs::remove_file(&case_received);
            let request = SpawnSessionRequest::from_options(
                "w".into(),
                SpawnOptions::new("/bin/sh", &root)
                    .args(["-c", &script])
                    .env("RECEIVED", &case_received),
                false,
            );
            let id = client.spawn_session(request).unwrap().id;
            let deadline = end();
            while !client
                .program_status(id)
                .ok()
                .and_then(|s| s.status)
                .is_some_and(|s| s.state == crate::terminal::State::Working)
            {
                assert!(
                    Instant::now() < deadline,
                    "{label}: stand-in never reported Working"
                );
                thread::sleep(Duration::from_millis(10));
            }

            // Reset snapshot counter so the guarded message sees #1 (guard) ok,
            // #2 (try_now initial look) ok, and #3 (inside settled/rests) fail.
            snap_count.store(0, Ordering::Release);
            let told = Arc::<Told>::default();
            let queue = Queue::new(&client, id, Arc::clone(&told) as Arc<dyn Heard>);

            let (go, wait_rx) = sync_channel::<()>(1);
            queue
                .put(Change::Hold(Box::new(move |_| {
                    let _ = wait_rx.recv();
                })))
                .unwrap();
            let (reply, answer_rx) = sync_channel(1);
            let message = Message {
                text: "hi".to_owned(),
                paste: false,
                call: Default::default(),
                came: Instant::now(),
                whom,
                met: Default::default(),
                guard: deliver::TurnGuard {
                    empty_only: true,
                    before_send: Some(Arc::new(|_| None)),
                    handover: None,
                },
            };
            queue.put(Change::Message { message, reply }).unwrap();
            queue.put(Change::Write(b"abc".to_vec())).unwrap();
            queue.put(Change::Write(b"def".to_vec())).unwrap();
            drop(go);

            let answer = answer_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(queue.flush(end()));
            assert_eq!(
                answer,
                Answer::Not {
                    stage: deliver::Stage::Untouched,
                    why: deliver::Why::Slow,
                    stashed: false,
                },
                "{label}: 3rd snapshot failure during settling must retry with Why::Slow, got {answer:?}"
            );
            assert!(
                lock(&told.0).is_empty(),
                "{label}: queued user keys must not be dropped: {:?}",
                *lock(&told.0)
            );
            let deadline = end();
            loop {
                let bytes = std::fs::read(&case_received).unwrap_or_default();
                if bytes.len() >= 6 {
                    assert_eq!(
                        bytes, b"abcdef",
                        "{label}: user keys must arrive in exact byte order"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{label}: expected exact bytes b\"abcdef\"; got {:?}",
                    String::from_utf8_lossy(&bytes)
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = received;
        server.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ordinary_message_bad_snapshot_keeps_user_keys_in_order() {
        let root = std::env::temp_dir().join(format!("rt-in-ord-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let received = root.join("received.bin");
        let real = root.join("real.sock");
        let path = root.join("proxy.sock");
        let server = DaemonServer::start(&real).unwrap();

        let snap_count = Arc::new(AtomicUsize::new(0));
        let snap_count_in = Arc::clone(&snap_count);
        let listener = UnixListener::bind(&path).unwrap();
        let real_for_listener = real.clone();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let real = real_for_listener.clone();
                let snap_count = Arc::clone(&snap_count_in);
                thread::spawn(move || {
                    let Ok(mut upstream) = UnixStream::connect(&real) else {
                        return;
                    };
                    let mut from_client = BufReader::new(client.try_clone().unwrap());
                    let mut from_server = BufReader::new(upstream.try_clone().unwrap());
                    let mut client = client;
                    let (mut req, mut resp) = (String::new(), String::new());
                    loop {
                        if from_client.read_line(&mut req).unwrap() == 0 {
                            return;
                        }
                        if req.contains(r#""op":"snapshot""#)
                            && snap_count.fetch_add(1, Ordering::AcqRel) == 0
                        {
                            let err = "{\"ok\":false,\"error\":\"snapshot failed\"}\n";
                            let _ = client.write_all(err.as_bytes());
                            req.clear();
                            continue;
                        }
                        if upstream.write_all(req.as_bytes()).is_err()
                            || from_server.read_line(&mut resp).unwrap() == 0
                            || client.write_all(resp.as_bytes()).is_err()
                        {
                            return;
                        }
                        req.clear();
                        resp.clear();
                    }
                });
            }
        });

        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let script = "stty raw -echo; exec /usr/bin/tee \"$RECEIVED\"";
        let request = SpawnSessionRequest::from_options(
            "w".into(),
            SpawnOptions::new("/bin/sh", &root)
                .args(["-c", script])
                .env("RECEIVED", &received),
            false,
        );
        let id = client.spawn_session(request).unwrap().id;
        let told = Arc::<Told>::default();
        let queue = Queue::new(&client, id, Arc::clone(&told) as Arc<dyn Heard>);
        let (go, wait_rx) = sync_channel::<()>(1);
        queue
            .put(Change::Hold(Box::new(move |_| {
                let _ = wait_rx.recv();
            })))
            .unwrap();
        let (reply, answer_rx) = sync_channel(1);
        let message = Message {
            text: "hi".to_owned(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: deliver::For::Claude,
            met: Default::default(),
            guard: deliver::TurnGuard::default(),
        };
        queue.put(Change::Message { message, reply }).unwrap();
        queue.put(Change::Write(b"abc".to_vec())).unwrap();
        queue.put(Change::Write(b"def".to_vec())).unwrap();
        drop(go);

        let answer = answer_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(queue.flush(end()));
        assert_eq!(
            answer,
            Answer::Not {
                stage: deliver::Stage::Untouched,
                why: deliver::Why::Slow,
                stashed: false,
            }
        );
        assert!(
            lock(&told.0).is_empty(),
            "user keys must never be dropped after one failed look: {:?}",
            *lock(&told.0)
        );
        let deadline = end();
        loop {
            let bytes = std::fs::read(&received).unwrap_or_default();
            if bytes.len() >= 6 {
                assert_eq!(
                    bytes, b"abcdef",
                    "user keys must arrive in exact byte order"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "expected b\"abcdef\"; got {:?}",
                String::from_utf8_lossy(&bytes)
            );
            thread::sleep(Duration::from_millis(10));
        }
        server.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }
}
