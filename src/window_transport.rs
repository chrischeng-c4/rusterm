//! What the window knows of the tabs of `rustermd`, and the threads that keep
//! it current. The thread that draws reads it and never waits. See
//! `docs/window-and-rustermd.md`.

use std::collections::BTreeMap;
use std::io;
use std::net::Shutdown;
use std::ops::Bound::{Excluded, Unbounded};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::daemon::{DaemonPush, ProgramStatusReply, SessionInfo, DAEMON_PROTOCOL_VERSION};
use crate::daemon_client::{
    line_in, DaemonClient, DaemonSessionTransport, Subscription, CLIENT_IO_TIMEOUT,
};
use crate::deliver::{Answer, Message, Why};
use crate::live::SessionId;
use crate::names::{CLI, DAEMON};
use crate::seen;
use crate::slow_record::{lock, Record, Times};
use crate::tab_input::{self, Change};
use crate::terminal::{
    ExitStatus, LogicalLine, Position, ProgramStatus, Prompt, SearchMatch, Snapshot,
};
use crate::transport::{
    ClearDone, CopyDone, FollowDone, Hold, MakeSteps, SearchDone, SentDone, SessionTransport,
};

/// Two, so that the tab the user goes to is read while the answer for the one
/// before is late.
const SCREEN_READERS: usize = 2;
/// The pause before a question that failed is asked again.
const AGAIN: Duration = Duration::from_millis(250);
/// The same while `rustermd` cannot be reached.
const LATER: Duration = Duration::from_secs(1);
/// The most that [`News::Details`] wait for another wake of the window.
const DETAILS_WAIT: Duration = Duration::from_secs(5);
/// While nobody sees the window, the time from one screen of the tab in view
/// to the next.
const UNSEEN_WAIT: Duration = Duration::from_secs(1);

/// Whether an error means that `rustermd` is gone, and not one answer of it.
pub(crate) fn daemon_gone(error: &io::Error) -> bool {
    use io::ErrorKind::{
        BrokenPipe, ConnectionAborted, ConnectionRefused, ConnectionReset, NotConnected, NotFound,
        UnexpectedEof,
    };
    matches!(
        error.kind(),
        BrokenPipe
            | ConnectionAborted
            | ConnectionRefused
            | ConnectionReset
            | NotConnected
            | NotFound
            | UnexpectedEof
    )
}

/// Whether `rustermd` answered, and the answer is an error.
pub(crate) fn said_no(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Other && error.raw_os_error().is_none()
}

/// The state of a tab as last read.
struct State {
    exit: Option<ExitStatus>,
    status: Option<ProgramStatus>,
    pid: Option<u32>,
    /// The number of the question that this answers. Two readers can ask for
    /// one tab, and an older answer must not replace a newer one.
    asked: u64,
}

/// The writes of the user, as `rustermd` counts them. Own ones count before
/// they are sent.
#[derive(Default)]
struct Typed {
    count: u64,
    /// Own writes without an answer.
    open: usize,
    /// Changes with each start and end of an own write.
    turn: u64,
}

/// What an answer brought, for the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum News {
    Nothing,
    /// Only what the window does not show of a hidden tab.
    Details,
    Change,
}

/// The report without what only the Inspector shows, for the tab in view.
fn outline(status: Option<&ProgramStatus>) -> Option<ProgramStatus> {
    status.map(|status| ProgramStatus {
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        ..status.clone()
    })
}

/// What the window knows of one tab.
struct Mirror {
    screen: Mutex<Arc<Snapshot>>,
    state: Mutex<State>,
    folder: Arc<Mutex<PathBuf>>,
    branch: Arc<Mutex<Option<String>>>,
    /// The screen was never read, or is from before the tab was hidden and it
    /// changed since.
    old: AtomicBool,
    typed: Mutex<Typed>,
    times: Arc<Times>,
}

impl Mirror {
    fn input_starts(&self, writes: u64) {
        let mut typed = lock(&self.typed);
        typed.count += writes;
        typed.open += 1;
        typed.turn += 1;
    }

    /// `counts` for a write that is known to count only now.
    fn input_ends(&self, counts: bool) {
        let mut typed = lock(&self.typed);
        typed.count += u64::from(counts);
        typed.open -= 1;
        typed.turn += 1;
    }

    /// The turn of the writes, for [`Self::take_state`]. `None` during one.
    fn quiet_turn(&self) -> Option<u64> {
        let typed = lock(&self.typed);
        (typed.open == 0).then_some(typed.turn)
    }

    /// `turn` is from before the question.
    fn take_state(&self, asked: u64, turn: Option<u64>, reply: ProgramStatusReply) -> News {
        let mut state = lock(&self.state);
        if asked < state.asked {
            return News::Nothing;
        }
        {
            // With no own write in between, the answer is the truth, also when
            // it is lower: an own write may never have arrived.
            let mut typed = lock(&self.typed);
            typed.count = if turn == Some(typed.turn) {
                reply.user_input_seq
            } else {
                typed.count.max(reply.user_input_seq)
            };
        }
        let pid = reply.pid.or(state.pid);
        // Both are stored, whatever the first comparison says.
        let folder = std::mem::replace(&mut *lock(&self.folder), reply.folder.clone());
        let branch = std::mem::replace(&mut *lock(&self.branch), reply.branch.clone());
        let moved = (folder, branch) != (reply.folder, reply.branch);
        let news = if moved
            || (state.exit, state.pid) != (reply.exit, pid)
            || outline(state.status.as_ref()) != outline(reply.status.as_ref())
        {
            News::Change
        } else if state.status != reply.status {
            News::Details
        } else {
            News::Nothing
        };
        *state = State {
            exit: reply.exit,
            status: reply.status,
            pid,
            asked,
        };
        news
    }

    /// Only one reader at a time has the screen of a tab. The comparison holds
    /// no lock, so the window never waits for it.
    fn take_screen(&self, fresh: Snapshot) -> News {
        let last = Arc::clone(&lock(&self.screen));
        if *last == fresh {
            return News::Nothing;
        }
        *lock(&self.screen) = Arc::new(fresh);
        News::Change
    }
}

/// A tab that the readers look after.
struct Entry {
    mirror: Arc<Mirror>,
    shown: bool,
    /// Its screen was read once. That is done for a hidden tab too, so that
    /// it has one to show.
    read: bool,
    /// When its screen was last asked for since it was shown.
    screen_at: Option<Instant>,
    /// The question for its screen is from before it was shown.
    asked_before: bool,
    /// It changed since the last question for its state, or for its screen.
    state_due: bool,
    screen_due: bool,
    /// A question for its state alone, or for its screen, is on its way.
    state_asked: bool,
    screen_asked: bool,
    /// The window was told of an answer, since `rustermd` is there.
    told: bool,
    /// The window has not heard of its newest [`News::Details`].
    details: bool,
}

impl Entry {
    /// What changed while nobody saw it is still marked. The rest is current.
    fn comes_into_view(&mut self) {
        if self.screen_due || self.screen_asked {
            self.mirror.old.store(true, Ordering::Release);
            self.asked_before = self.screen_asked;
        }
    }
}

#[derive(Default)]
struct Work {
    tabs: BTreeMap<SessionId, Entry>,
    /// The last tab that the state reader took, so that each gets its turn.
    last: SessionId,
    /// When the window hears of the details that wait, at the latest.
    details_due: Option<Instant>,
    /// macOS said that nobody can see the window, and no key came since.
    unseen: bool,
    stop: bool,
}

impl Work {
    /// A tab with details, once their time has come.
    fn take_due(&mut self) -> Option<SessionId> {
        self.details_due.take_if(|due| *due <= Instant::now())?;
        let mut waiting = self.tabs.iter().filter(|(_, tab)| tab.details);
        waiting.next().map(|(&id, _)| id)
    }

    /// How long the screen of this tab still has to wait, when nobody sees it.
    fn screen_left(&self, tab: &Entry) -> Option<Duration> {
        let next = tab.screen_at.filter(|_| self.unseen && tab.shown)? + UNSEEN_WAIT;
        Some(next.saturating_duration_since(Instant::now()))
    }

    fn screen_waits(&self, tab: &Entry) -> bool {
        self.screen_left(tab).is_some_and(|left| !left.is_zero())
    }

    /// The time until the first screen that waits. It can be over by now.
    fn next_screen(&self) -> Option<Duration> {
        let due = |tab: &&Entry| tab.screen_due && !tab.screen_asked;
        let waiting = self.tabs.values().filter(due);
        waiting.filter_map(|tab| self.screen_left(tab)).min()
    }

    /// The window is seen, or not. Returns whether that is new: the screens and
    /// the state of the tab in view then have other readers.
    fn is_seen(&mut self, seen: bool) -> bool {
        if self.unseen != seen {
            return false;
        }
        self.unseen = !seen;
        for tab in self.tabs.values_mut().filter(|tab| seen && tab.shown) {
            tab.comes_into_view();
            if tab.details {
                self.details_due = Some(Instant::now());
            }
        }
        true
    }

    /// The next tab to read, with the mark taken off.
    fn take(&mut self, screens: bool) -> Option<(SessionId, Arc<Mirror>)> {
        if screens {
            let due = |tab: &Entry| tab.screen_due && !tab.screen_asked && !self.screen_waits(tab);
            let find = |wanted: &dyn Fn(&Entry) -> bool| {
                let found = self.tabs.iter().find(|(_, tab)| due(tab) && wanted(tab));
                found.map(|(&id, _)| id)
            };
            let id = find(&|tab| tab.shown).or_else(|| find(&|tab| !tab.read))?;
            let tab = self.tabs.get_mut(&id)?;
            (tab.screen_due, tab.state_due, tab.screen_asked) = (false, false, true);
            tab.screen_at = tab.shown.then(Instant::now);
            return Some((id, Arc::clone(&tab.mirror)));
        }
        // The state does not wait for a screen that has to.
        let due = |tab: &Entry| {
            (!tab.shown || self.screen_waits(tab)) && tab.state_due && !tab.state_asked
        };
        let id = self
            .tabs
            .range((Excluded(self.last), Unbounded))
            .chain(self.tabs.range(..=self.last))
            .find_map(|(&id, tab)| due(tab).then_some(id))?;
        self.last = id;
        let tab = self.tabs.get_mut(&id)?;
        (tab.state_due, tab.state_asked) = (false, true);
        Some((id, Arc::clone(&tab.mirror)))
    }
}

struct Shared {
    work: Mutex<Work>,
    changed: Condvar,
    asked: AtomicU64,
    /// The same as in `Work`, for a look without its lock.
    unseen: AtomicBool,
    /// What tells these readers, and others, whether the window is seen.
    seen: seen::Seen,
    /// The last question failed because `rustermd` is gone.
    lost: AtomicBool,
    /// It said that it ends, or its messages ended. It does not come back.
    ended: AtomicBool,
}

impl Shared {
    /// `printed` when `rustermd` says that the program printed.
    fn mark(&self, id: SessionId, printed: bool) -> bool {
        let mut work = lock(&self.work);
        let Some(tab) = work.tabs.get_mut(&id) else {
            return false;
        };
        if printed {
            tab.mirror.times.printed();
        }
        (tab.state_due, tab.screen_due) = (true, true);
        drop(work);
        self.changed.notify_all();
        true
    }
}

impl Shared {
    /// macOS or the user says whether the window is seen.
    fn is_seen(&self, seen: bool) {
        let mut work = lock(&self.work);
        let is_new = work.is_seen(seen);
        self.unseen.store(work.unseen, Ordering::Release);
        drop(work);
        if is_new {
            self.changed.notify_all();
        }
    }

    /// The user does something in the window, so it is seen, whatever macOS
    /// says. A key takes no lock of the readers for that.
    fn is_used(&self) {
        if self.unseen.load(Ordering::Acquire) {
            // To everybody who goes by it, and so to these readers too.
            self.seen.set(true);
        }
    }

    /// The window hears of the next answer for the tab, also of an equal one.
    fn mark_untold(&self, id: SessionId) {
        if let Some(tab) = lock(&self.work).tabs.get_mut(&id) {
            tab.told = false;
        }
        self.mark(id, false);
    }

    fn mark_all(&self) {
        for tab in lock(&self.work).tabs.values_mut() {
            (tab.state_due, tab.screen_due) = (true, true);
        }
        self.changed.notify_all();
    }
}

/// Has the tab counted and read as its queue goes on.
struct Input {
    id: SessionId,
    mirror: Arc<Mirror>,
    readers: Arc<Shared>,
}

impl tab_input::Heard for Input {
    fn starts(&self, writes: u64) {
        self.mirror.times.put(writes > 0);
        self.mirror.input_starts(writes);
    }

    fn ends(&self, typed: bool, look: bool) {
        self.mirror.input_ends(typed);
        self.mirror.times.done(look);
        if look {
            self.readers.mark(self.id, false);
        }
    }

    fn lost(&self, bytes: usize, why: &str) {
        eprintln!(
            "{CLI}: input of the tab {} was not typed, about {bytes} bytes: {why}",
            self.id
        );
    }
}

/// Hears the messages of `rustermd`, also after their connection broke:
/// `rustermd` drops a subscriber that did not read for 2 s, for example on a
/// Mac that slept. Dropping it ends the subscription.
pub(crate) struct Listener(Arc<Listening>);

#[derive(Default)]
struct Listening {
    /// The connection now, and whether to stop.
    now: Mutex<(Option<UnixStream>, bool)>,
    changed: Condvar,
}

impl Listener {
    /// Returns at once: the window has no picture yet and must not wait. `pid`
    /// is the `rustermd` whose tabs the window has.
    pub(crate) fn start(
        client: &Arc<DaemonClient>,
        readers: &Arc<Readers>,
        pid: u32,
        on_push: impl Fn(DaemonPush) + Send + 'static,
    ) -> io::Result<Self> {
        Self::start_within(client, readers, pid, CLIENT_IO_TIMEOUT, on_push)
    }

    /// `limit` is for the first answer to each subscription.
    fn start_within(
        client: &Arc<DaemonClient>,
        readers: &Arc<Readers>,
        pid: u32,
        limit: Duration,
        on_push: impl Fn(DaemonPush) + Send + 'static,
    ) -> io::Result<Self> {
        let shared = Arc::<Listening>::default();
        let (listening, client) = (Arc::clone(&shared), Arc::clone(client));
        let readers = Arc::clone(&readers.shared);
        crate::threads::start(concat!(crate::names::daemon!(), "-sub"), move || {
            while let Some(mut subscription) = listening.subscribe(&client, &readers, pid, limit) {
                let since = Instant::now();
                if subscription.hear(&on_push) {
                    readers.ended.store(true, Ordering::Release);
                    return;
                }
                // One that ends at once each time must not keep this
                // thread busy.
                listening.pause(LATER.saturating_sub(since.elapsed()));
            }
        })?;
        Ok(Self(shared))
    }
}

/// The thread is not waited for: it may ask for something just now.
impl Drop for Listener {
    fn drop(&mut self) {
        let stream = {
            let mut now = lock(&self.0.now);
            now.1 = true;
            now.0.take()
        };
        self.0.changed.notify_all();
        if let Some(stream) = stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Listening {
    /// Subscribes, as soon as the same `rustermd` answers. `None` when it is
    /// another one, whose tabs have the same numbers, or at the end.
    fn subscribe(
        &self,
        client: &DaemonClient,
        readers: &Shared,
        pid: u32,
        limit: Duration,
    ) -> Option<Subscription> {
        let mut said = false;
        loop {
            if lock(&self.now).1 {
                return None;
            }
            let opened = match client.hello(DAEMON_PROTOCOL_VERSION) {
                Ok(info) if info.daemon_pid != pid => {
                    readers.ended.store(true, Ordering::Release);
                    return None;
                }
                Ok(_) => client.open_subscription_within(limit),
                Err(error) => {
                    if daemon_gone(&error) {
                        readers.lost.store(true, Ordering::Release);
                    }
                    Err(error)
                }
            };
            match opened {
                Ok(next) => {
                    let mut now = lock(&self.now);
                    if now.1 {
                        return None;
                    }
                    now.0 = next.stream().ok();
                    drop(now);
                    // What changed meanwhile, nobody has said.
                    readers.mark_all();
                    return Some(next);
                }
                // Not for each try: there is one every second.
                Err(error) if !said => {
                    said = true;
                    eprintln!("{CLI}: no news of the tabs from {DAEMON}, trying again: {error}");
                }
                Err(_) => {}
            }
            self.pause(LATER);
        }
    }

    /// Ends early when the window ends.
    fn pause(&self, limit: Duration) {
        let now = lock(&self.now);
        let waited = self.changed.wait_timeout_while(now, limit, |now| !now.1);
        drop(waited);
    }
}

/// The threads that read the tabs of one window. They end with it, and are not
/// waited for: a question may be on its way.
pub(crate) struct Readers {
    shared: Arc<Shared>,
    /// Where a tab says that it was late, for the tabs that come after it.
    record: OnceLock<Record>,
}

impl Drop for Readers {
    fn drop(&mut self) {
        lock(&self.shared.work).stop = true;
        self.shared.changed.notify_all();
    }
}

impl Readers {
    /// `looked` is called after each look at a tab, and `wake` only
    /// when the window has to know what was found.
    pub(crate) fn start(
        client: &Arc<DaemonClient>,
        looked: impl Fn() + Send + Sync + 'static,
        wake: impl Fn(SessionId) + Send + Sync + 'static,
    ) -> io::Result<Arc<Self>> {
        let readers = Arc::new(Self {
            shared: Arc::new(Shared {
                work: Mutex::default(),
                changed: Condvar::new(),
                asked: AtomicU64::new(0),
                unseen: AtomicBool::new(false),
                seen: seen::of_this_window(),
                lost: AtomicBool::new(false),
                ended: AtomicBool::new(false),
            }),
            record: OnceLock::new(),
        });
        let heard = Arc::downgrade(&readers.shared);
        readers.shared.seen.tell(move |seen| {
            if let Some(shared) = heard.upgrade() {
                shared.is_seen(seen);
            }
        });
        let tell = Arc::new(Tell {
            looked: Box::new(looked),
            wake: Box::new(wake),
        });
        for number in 0..=SCREEN_READERS {
            let screens = number > 0;
            let (shared, client) = (Arc::clone(&readers.shared), Arc::clone(client));
            let tell = Arc::clone(&tell);
            let name = if screens { "tab-screens" } else { "tab-states" };
            crate::threads::start(name, move || read(&shared, &client, screens, &tell))?;
        }
        Ok(readers)
    }

    pub(crate) fn record_to(&self, record: Record) {
        let _ = self.record.set(record);
    }

    /// The program of the tab printed. `false` for a tab that is not one of
    /// these.
    pub(crate) fn mark(&self, id: SessionId) -> bool {
        self.shared.mark(id, true)
    }

    /// The tabs with news that the window was not woken for.
    pub(crate) fn take_details(&self) -> Vec<SessionId> {
        let mut work = lock(&self.shared.work);
        work.details_due = None;
        let waiting = work.tabs.iter_mut();
        waiting
            .filter_map(|(&id, tab)| std::mem::take(&mut tab.details).then_some(id))
            .collect()
    }

    /// The `rustermd` that has these tabs has ended. One that answers now is
    /// another one.
    pub(crate) fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    pub(crate) fn lost(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire) || self.shared.lost.load(Ordering::Acquire)
    }

    fn show(&self, id: SessionId, shown: bool) {
        let mut work = lock(&self.shared.work);
        let (mut due, mut reads) = (false, false);
        if let Some(tab) = work.tabs.get_mut(&id) {
            due = shown && tab.details;
            // What `Work::take` gives a reader for a shown and a hidden tab.
            reads = if shown { tab.screen_due } else { tab.state_due };
            if shown && !tab.shown {
                tab.comes_into_view();
                tab.screen_at = None;
            }
            match (tab.shown, shown) {
                (false, true) => {
                    let old = tab.mirror.old.load(Ordering::Acquire);
                    tab.mirror.times.shown(old);
                }
                (true, false) => tab.mirror.times.hidden(),
                _ => {}
            }
            tab.shown = shown;
        }
        if due {
            work.details_due = Some(Instant::now());
        }
        drop(work);
        if due || reads {
            self.shared.changed.notify_all();
        }
    }
}

struct Tell {
    looked: Box<dyn Fn() + Send + Sync>,
    wake: Box<dyn Fn(SessionId) + Send + Sync>,
}

/// The next tab to read. `Err` is a tab whose details are due.
fn next(shared: &Shared, screens: bool) -> Option<Result<(SessionId, Arc<Mirror>), SessionId>> {
    let mut work = lock(&shared.work);
    loop {
        if work.stop {
            return None;
        }
        // One reader looks after the time.
        if let Some(id) = (!screens).then(|| work.take_due()).flatten() {
            return Some(Err(id));
        }
        if let Some(next) = work.take(screens) {
            return Some(Ok(next));
        }
        let left = if screens {
            work.next_screen()
        } else {
            let due = work.details_due;
            due.map(|due| due.saturating_duration_since(Instant::now()))
        };
        work = match left {
            Some(left) => {
                let woken = shared.changed.wait_timeout(work, left);
                woken.unwrap_or_else(PoisonError::into_inner).0
            }
            None => shared
                .changed
                .wait(work)
                .unwrap_or_else(PoisonError::into_inner),
        };
    }
}

fn read(shared: &Shared, client: &DaemonClient, screens: bool, tell: &Tell) {
    while let Some(next) = next(shared, screens) {
        let (id, mirror) = match next {
            Ok(next) => next,
            Err(id) => {
                (tell.wake)(id);
                continue;
            }
        };
        let asked = shared.asked.fetch_add(1, Ordering::AcqRel) + 1;
        let turn = mirror.quiet_turn();
        let (began, mut other) = (Instant::now(), false);
        let mut found = News::Nothing;
        let answer = client.program_status(id).and_then(|reply| {
            let state = mirror.take_state(asked, turn, reply);
            // Told also when the screen that belongs to it does not come.
            found = state;
            if screens {
                let screen = mirror.take_screen(client.snapshot(id)?);
                other = screen == News::Change;
                found = state.max(screen);
            }
            Ok(())
        });
        let gone = answer.as_ref().is_err_and(daemon_gone);
        let turned = shared.lost.swap(gone, Ordering::AcqRel) != gone;
        let mut wakes = turned;
        // The last change is never skipped, whatever kept the answer away.
        // Only an answer that says no is one, as for a tab that is closed.
        let again = answer.as_ref().is_err_and(|error| !said_no(error))
            && !shared.ended.load(Ordering::Acquire);
        if again {
            thread::sleep(if gone { LATER } else { AGAIN });
        }
        let mut work = lock(&shared.work);
        if work.stop {
            return;
        }
        if turned && !gone {
            // Also a tab that nobody marks: its answer may have come before.
            for tab in work.tabs.values_mut() {
                (tab.told, tab.state_due, tab.screen_due) = (false, true, true);
            }
        }
        let mut waits = false;
        let seen = !work.unseen;
        // Not there: the tab was closed in the meantime.
        if let Some(tab) = work.tabs.get_mut(&id) {
            if screens {
                tab.screen_asked = false;
            } else {
                tab.state_asked = false;
            }
            if screens && answer.is_ok() {
                tab.read = true;
                let mut current = false;
                if std::mem::take(&mut tab.asked_before) {
                    tab.screen_due = true;
                } else {
                    // From now on the wheel and the pointer do something.
                    current = mirror.old.swap(false, Ordering::AcqRel);
                    wakes |= current;
                }
                mirror.times.screen(began, other, current);
            }
            wakes |= answer.is_ok() && !std::mem::replace(&mut tab.told, true);
            wakes |= found == News::Change || found == News::Details && tab.shown && seen;
            // Until the window takes them, also with a wake for this tab.
            tab.details |= found == News::Details && !wakes;
            waits = tab.details;
            tab.state_due |= again;
            tab.screen_due |= again && screens;
        }
        if waits {
            let end = Instant::now() + DETAILS_WAIT;
            work.details_due.get_or_insert(end);
        }
        drop(work);
        // Another reader may take what this one could not.
        shared.changed.notify_all();
        if answer.is_ok() {
            (tell.looked)();
        }
        if wakes {
            (tell.wake)(id);
        }
    }
}

/// A tab of `rustermd` in the window. What is read comes from the mirror.
pub(crate) struct WindowTransport {
    id: SessionId,
    client: Arc<DaemonClient>,
    direct: Arc<DaemonSessionTransport>,
    mirror: Arc<Mirror>,
    readers: Arc<Readers>,
    input: tab_input::Queue,
    /// The last input was refused, and the log says so.
    refused: AtomicBool,
}

impl WindowTransport {
    /// The tab that `info` describes. Its screen arrives when it is shown.
    pub(crate) fn attach(
        client: &Arc<DaemonClient>,
        readers: &Arc<Readers>,
        info: &SessionInfo,
        folder: Arc<Mutex<PathBuf>>,
        branch: Arc<Mutex<Option<String>>>,
    ) -> Self {
        let direct = DaemonSessionTransport::unread(Arc::clone(client), info.id, info.pid);
        let mirror = Arc::new(Mirror {
            screen: Mutex::new(direct.last_screen()),
            state: Mutex::new(State {
                exit: info.exit,
                status: info.status.clone(),
                pid: info.pid,
                asked: 0,
            }),
            folder,
            branch,
            old: AtomicBool::new(true),
            typed: Mutex::new(Typed {
                count: info.user_input_seq,
                ..Typed::default()
            }),
            times: Times::new(info.id, readers.record.get().cloned()),
        });
        lock(&readers.shared.work).tabs.insert(
            info.id,
            Entry {
                mirror: Arc::clone(&mirror),
                shown: false,
                read: false,
                screen_at: None,
                asked_before: false,
                state_due: true,
                screen_due: true,
                state_asked: false,
                screen_asked: false,
                told: false,
                details: false,
            },
        );
        readers.shared.changed.notify_all();
        let input = Input {
            id: info.id,
            mirror: Arc::clone(&mirror),
            readers: Arc::clone(&readers.shared),
        };
        Self {
            input: tab_input::Queue::new(client, info.id, Arc::new(input)),
            refused: AtomicBool::new(false),
            id: info.id,
            client: Arc::clone(client),
            direct: Arc::new(direct),
            mirror,
            readers: Arc::clone(readers),
        }
    }

    /// Whether the program can take input, as far as the window knows.
    fn takes_input(&self) -> io::Result<()> {
        if lock(&self.mirror.state).exit.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self.readers.lost() {
            // Asked again, in case it answers now.
            self.readers.shared.mark(self.id, false);
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }

    /// Puts input of `bytes` into the queue. A key does not say that it was
    /// refused, so the log does, once until input is taken again.
    fn take_input(&self, bytes: usize, change: Change) -> io::Result<()> {
        let taken = self.takes_input().and_then(|()| self.input.put(change));
        let said = self.refused.swap(taken.is_err(), Ordering::AcqRel);
        match &taken {
            // Nobody expects a program that ended to take keys.
            Err(error) if !said && lock(&self.mirror.state).exit.is_none() => {
                eprintln!(
                    "{CLI}: the tab {} takes no input, {bytes} bytes refused: {error}",
                    self.id
                );
            }
            _ => {}
        }
        taken
    }

    /// Without a queue there is nobody left to tell.
    fn put(&self, change: Change) {
        let _ = self.input.put(change);
    }
}

impl Drop for WindowTransport {
    fn drop(&mut self) {
        let mut work = lock(&self.readers.shared.work);
        // The same tab can have been attached again.
        let same = |tab: &Entry| Arc::ptr_eq(&tab.mirror, &self.mirror);
        if work.tabs.get(&self.id).is_some_and(same) {
            work.tabs.remove(&self.id);
        }
    }
}

impl SessionTransport for WindowTransport {
    fn write_user(&self, bytes: &[u8]) -> io::Result<()> {
        self.readers.shared.is_used();
        let status = lock(&self.mirror.state).status.as_ref().map(|s| s.state);
        let change = match status {
            Some(crate::terminal::State::Blocked) => Change::Unmarked(bytes.to_vec()),
            _ => Change::Write(bytes.to_vec()),
        };
        self.take_input(bytes.len(), change)
    }

    fn write_wheel(&self, bytes: &[u8]) -> io::Result<()> {
        self.readers.shared.is_used();
        self.take_input(bytes.len(), Change::Unmarked(bytes.to_vec()))
    }

    fn write_checked(&self, size: usize, make: MakeSteps, done: SentDone) -> io::Result<()> {
        let bytes = size;
        self.take_input(size, Change::Checked { bytes, make, done })
    }

    fn write_user_checked(&self, size: usize, make: MakeSteps, done: SentDone) -> io::Result<()> {
        let bytes = size;
        self.take_input(size, Change::UserChecked { bytes, make, done })
    }

    fn write_human_command_checked(
        &self,
        size: usize,
        make: MakeSteps,
        done: SentDone,
    ) -> io::Result<()> {
        let bytes = size;
        self.take_input(size, Change::HumanCommand { bytes, make, done })
    }

    fn deliver(&self, message: Message) -> Answer {
        let (reply, answer) = sync_channel(1);
        let size = message.text.len();
        let why = |error: io::Error| match error.kind() {
            io::ErrorKind::WouldBlock => Why::Full,
            io::ErrorKind::BrokenPipe => Why::Ended,
            _ => Why::NoAnswer,
        };
        let taken = self.take_input(size, Change::Message { message, reply });
        let answer = taken.map_err(why).and_then(|()| {
            // Dropped before its turn, with the tab or with rustermd.
            answer
                .recv()
                .map_err(|_| self.takes_input().map_or_else(why, |()| Why::Ended))
        });
        answer.unwrap_or_else(|why| Answer::Not {
            why,
            stashed: false,
        })
    }

    fn hold_input(&self, until: Hold) {
        self.put(Change::Hold(until));
    }

    fn send_control_input(&self, text: &str, submit: bool) -> io::Result<()> {
        let control = Change::Control {
            text: text.to_owned(),
            submit,
        };
        self.take_input(text.len(), control)
    }

    fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> io::Result<()> {
        self.input.put(Change::Size(cols, rows, cell_w, cell_h))
    }

    fn scroll(&self, delta_lines: i32) {
        self.readers.shared.is_used();
        self.put(Change::Scroll(delta_lines));
    }

    fn scroll_to_bottom(&self) {
        self.put(Change::ToBottom);
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&lock(&self.mirror.screen))
    }

    /// Asks `rustermd` directly for the live screen (background tabs receive no
    /// mirror updates).
    fn fresh_snapshot(&self) -> io::Result<Arc<Snapshot>> {
        self.client.snapshot(self.id).map(Arc::new)
    }

    /// Asks `rustermd` and waits.
    fn tail_lines(&self, max_lines: usize) -> Vec<String> {
        self.direct.tail_lines(max_lines)
    }

    /// Asks `rustermd` and waits.
    fn text_between(&self, start: Position, end: Position) -> String {
        self.direct.text_between(start, end)
    }

    fn copy_between(&self, start: Position, end: Position, done: CopyDone) {
        let direct = Arc::clone(&self.direct);
        // Without a thread `done` is dropped, which its owner sees.
        let _ = thread::Builder::new()
            .name("tab-copy".into())
            .spawn(move || direct.copy_between(start, end, done));
    }

    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        let state = lock(&self.mirror.state);
        (state.exit, state.status.clone())
    }

    fn acknowledge_status(&self) {
        self.put(Change::Acknowledge);
    }

    /// Asks `rustermd` and waits.
    fn prompt(&self) -> Prompt {
        self.direct.prompt()
    }

    /// Asks `rustermd` and waits.
    fn type_at_prompt(&self, line: &str) -> io::Result<Prompt> {
        self.input.type_at_prompt(line)
    }

    fn pid(&self) -> Option<u32> {
        lock(&self.mirror.state).pid
    }

    fn terminate(&self) {
        self.input.close();
    }

    fn wait(&self) {
        // The daemon owns the program and ends it.
    }

    fn user_input_seq(&self) -> u64 {
        lock(&self.mirror.typed).count
    }

    fn search(&self, query: &str, done: SearchDone) {
        self.direct.search(query, done);
    }

    /// Asks `rustermd` and waits.
    fn scroll_to_match(&self, query: &str, found: SearchMatch) -> Option<SearchMatch> {
        let now = self.direct.scroll_to_match(query, found);
        self.readers.shared.mark(self.id, false);
        now
    }

    /// Asks `rustermd` and waits.
    fn clear_scrollback(&self) -> bool {
        let cleared = self.direct.clear_scrollback();
        self.readers.shared.mark(self.id, false);
        cleared
    }

    fn follow_match(&self, query: &str, found: SearchMatch, done: FollowDone) {
        let query = query.to_owned();
        self.put(Change::ToMatch { query, found, done });
    }

    fn clear_later(&self, done: ClearDone) {
        self.put(Change::Clear(done));
    }

    fn drop_input(&self) {
        self.input.drop_input();
    }

    fn flush(&self, end: Instant) -> bool {
        self.input.flush(end)
    }

    fn logical_line(&self, line: usize) -> Option<LogicalLine> {
        line_in(&self.snapshot(), line)
    }

    fn set_shown(&self, shown: bool) {
        self.readers.show(self.id, shown);
    }

    fn times(&self) -> Option<&Times> {
        Some(&self.mirror.times)
    }

    fn sync_state(&self) -> io::Result<()> {
        let asked = self.readers.shared.asked.fetch_add(1, Ordering::AcqRel) + 1;
        let turn = self.mirror.quiet_turn();
        let reply = self.client.program_status(self.id)?;
        if self.mirror.take_state(asked, turn, reply) != News::Nothing {
            // The reader will find nothing new in it.
            self.readers.shared.mark_untold(self.id);
        }
        Ok(())
    }

    fn is_current(&self) -> bool {
        !self.mirror.old.load(Ordering::Acquire)
    }
}

#[cfg(test)]
impl WindowTransport {
    pub(crate) fn half_written_for_test(&self) -> bool {
        self.input.half_written()
    }

    pub(crate) fn last_keys_drawn_for_test(&self, before: &str) -> crate::last_keys::Drawn {
        self.input.last_keys_drawn_for_test(before)
    }
}

#[cfg(test)]
#[path = "subscription_tests.rs"]
mod subscription_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{DaemonServer, SpawnSessionRequest};
    use crate::deliver::Met;
    use crate::seen::Seen;
    use crate::terminal::SpawnOptions;

    fn until(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "timeout: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn attached(
        name: &str,
    ) -> (
        DaemonServer,
        Arc<DaemonClient>,
        Arc<Readers>,
        WindowTransport,
    ) {
        // Two tests may take the same name.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/rt-wt-{}-{name}-{n}.sock", std::process::id()));
        let server = DaemonServer::start(&path).unwrap();
        let client = Arc::new(DaemonClient::connect(&path).unwrap());
        let options = SpawnOptions::new("/bin/cat", "/");
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let info = client.spawn_session(request).unwrap();
        let readers = Readers::start(&client, || {}, |_| {}).unwrap();
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        (server, client, readers, tab)
    }

    /// As [`attached`], with the tabs that the window was woken for.
    fn told(name: &str) -> (Arc<DaemonClient>, Arc<Readers>, WindowTransport, Told) {
        let (server, client, quiet, tab) = attached(name);
        drop((quiet, tab));
        let looks = Arc::new(AtomicU64::new(0));
        let (tell, wakes) = std::sync::mpsc::channel();
        let looked = Arc::clone(&looks);
        let look = move || {
            looked.fetch_add(1, Ordering::AcqRel);
        };
        let wake = move |id| {
            let _ = tell.send(id);
        };
        let readers = Readers::start(&client, look, wake).unwrap();
        let info = client.status().unwrap().sessions.remove(0);
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        let told = Told {
            wakes,
            looks,
            server,
        };
        assert!(told.woken() > 0, "the first answer");
        (client, readers, tab, told)
    }

    struct Told {
        wakes: std::sync::mpsc::Receiver<SessionId>,
        looks: Arc<AtomicU64>,
        server: DaemonServer,
    }

    impl Told {
        /// The first wake, however late, and those that follow it (#487).
        fn woken(&self) -> usize {
            let limit = Duration::from_secs(30);
            self.wakes.recv_timeout(limit).expect("a wake");
            1 + self.wakes_in(500)
        }

        /// The wakes until none has come for `quiet` ms.
        fn wakes_in(&self, quiet: u64) -> usize {
            let quiet = Duration::from_millis(quiet);
            std::iter::from_fn(|| self.wakes.recv_timeout(quiet).ok()).count()
        }
    }

    fn reports(client: &DaemonClient, id: SessionId, state: &str) {
        let line = format!("\x1b]7501;state={state}:app={state}\x07\r");
        client.write_user(id, line.as_bytes()).unwrap();
        until("the report", || {
            let status = client.program_status(id).unwrap().status;
            status.is_some_and(|status| status.app.as_deref() == Some(state))
        });
    }

    #[test]
    fn an_equal_answer_wakes_nobody_and_is_still_a_look_at_the_tab() {
        let (_client, readers, tab, told) = told("look");
        let looks = told.looks.load(Ordering::Acquire);
        readers.mark(tab.id);
        assert_eq!(told.wakes_in(500), 0);
        assert!(told.looks.load(Ordering::Acquire) > looks);
        told.server.shutdown();
    }

    /// No reader hears of the report by itself here.
    #[test]
    fn what_the_resume_guard_reads_first_still_wakes_the_window() {
        let (client, _readers, tab, told) = told("guard");
        reports(&client, tab.id, "blocked");
        assert_eq!(told.wakes_in(300), 0);
        tab.sync_state().unwrap();
        assert!(told.woken() > 0);
        tab.sync_state().unwrap();
        assert_eq!(told.wakes_in(500), 0, "nothing changed");
        told.server.shutdown();
    }

    #[test]
    fn every_tab_is_told_when_rustermd_answers_again() {
        let (client, readers, tab, told) = told("again");
        let request = SpawnSessionRequest::from_options(
            "w".into(),
            SpawnOptions::new("/bin/cat", "/"),
            false,
        );
        let info = client.spawn_session(request).unwrap();
        let other =
            WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        assert!(told.woken() > 0);
        readers.shared.lost.store(true, Ordering::Release);
        // Only this one has a question. Nobody says anything of the other.
        readers.mark(tab.id);
        let mut heard = Vec::new();
        while heard.len() < 2 {
            let limit = Duration::from_secs(30);
            let id = told.wakes.recv_timeout(limit).expect("a wake of each tab");
            if !heard.contains(&id) {
                heard.push(id);
            }
        }
        heard.sort_unstable();
        assert_eq!(heard, [tab.id, other.id]);
        told.server.shutdown();
    }

    /// Nothing else wakes the window here, as the system metrics do in the app.
    #[test]
    fn details_of_a_hidden_tab_wake_once_and_not_later_than_their_limit() {
        let (server, client, quiet, tab) = attached("details");
        drop((quiet, tab));
        let (tell, told) = std::sync::mpsc::channel();
        let readers = Readers::start(
            &client,
            || {},
            move |id| {
                let _ = tell.send((id, Instant::now()));
            },
        )
        .unwrap();
        let info = client.status().unwrap().sessions.remove(0);
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        let report = |state: &str, progress: u8| {
            let line = format!("\x1b]7501;state={state}:app=x:progress={progress}\x07\r");
            client.write_user(tab.id, line.as_bytes()).unwrap();
            until("the report", || {
                readers.mark(tab.id);
                let status = lock(&tab.mirror.state).status.clone();
                status.is_some_and(|status| status.progress == Some(progress))
            });
        };
        report("working", 1);
        let limit = Duration::from_secs(30);
        told.recv_timeout(limit).expect("a new state");
        while told.recv_timeout(Duration::from_millis(500)).is_ok() {}
        let start = Instant::now();
        report("working", 2);
        report("working", 3);
        let (id, at) = told.recv_timeout(Duration::from_secs(8)).expect("a wake");
        assert_eq!((id, readers.take_details()), (tab.id, vec![tab.id]));
        let waited = at - start;
        assert!(
            waited > DETAILS_WAIT - Duration::from_millis(500),
            "{waited:?}"
        );
        assert!(waited < DETAILS_WAIT + Duration::from_secs(1), "{waited:?}");
        // The window has them, so nothing is due. A new state does not wait.
        assert!(told.recv_timeout(Duration::from_millis(500)).is_err());
        report("blocked", 4);
        // Below DETAILS_WAIT, and long enough for a late thread (#487).
        let soon = DETAILS_WAIT - Duration::from_secs(2);
        assert!(told.recv_timeout(soon).is_ok());
        while told.recv_timeout(Duration::from_millis(500)).is_ok() {}
        // Nor do they wait once the tab is shown, also when no screen is due.
        report("blocked", 5);
        let read = || !lock(&readers.shared.work).tabs[&tab.id].state_due;
        until("no question", read);
        let mut work = lock(&readers.shared.work);
        work.tabs.get_mut(&tab.id).unwrap().screen_due = false;
        drop(work);
        assert!(told.recv_timeout(Duration::from_millis(500)).is_err());
        tab.set_shown(true);
        assert!(told.recv_timeout(soon).is_ok());
        server.shutdown();
    }

    fn in_window(tab: WindowTransport) -> std::rc::Rc<crate::live::Live> {
        crate::live::Live::from_transport(
            tab.id,
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::new(tab),
            surface_platform::Clipboard::memory(),
        )
    }

    /// The next window of this thread hears of `Seen`.
    fn covered(name: &str) -> (DaemonServer, Arc<DaemonClient>, WindowTransport, Seen) {
        let seen = Seen::default();
        seen::tell_next_window(&seen);
        let (server, client, readers, tab) = attached(name);
        tab.set_shown(true);
        until("the first screen", || {
            tab.is_current() && is_quiet(&readers, tab.id)
        });
        seen.set(false);
        (server, client, tab, seen)
    }

    /// The next screen of the tab is due in a minute, so no test here depends
    /// on how fast the machine is.
    fn waits_long(tab: &WindowTransport) {
        let later = Instant::now() + Duration::from_secs(60);
        let mut work = lock(&tab.readers.shared.work);
        work.tabs.get_mut(&tab.id).unwrap().screen_at = Some(later);
    }

    /// Types `text` into the tab, and marks it when `rustermd` has it.
    fn prints(client: &DaemonClient, tab: &WindowTransport, text: &str) {
        client.write_user(tab.id, text.as_bytes()).unwrap();
        until(text, || {
            let lines = client.tail_lines(tab.id, 3).unwrap();
            lines.concat().contains(text)
        });
        tab.readers.mark(tab.id);
    }

    /// As in a tab that was just shown: the wheel and the pointer must not act
    /// on a screen that is a second old.
    #[test]
    fn a_window_that_is_seen_again_has_no_current_screen_until_it_is_read() {
        let (server, client, tab, seen) = covered("seen-again");
        waits_long(&tab);
        prints(&client, &tab, "newest");
        let quiet = || {
            let work = lock(&tab.readers.shared.work);
            !work.tabs[&tab.id].state_due && !work.tabs[&tab.id].state_asked
        };
        until("its state", quiet);
        assert!(tab.is_current(), "nobody looks, so nothing changes");
        assert!(!tab.snapshot().text().contains("newest"), "it did not wait");
        // No answer can be put in its place while this is held.
        let screen = lock(&tab.mirror.screen);
        seen.set(true);
        assert!(!tab.is_current(), "the old screen counts as current");
        drop(screen);
        until("a current screen", || tab.is_current());
        assert!(tab.snapshot().text().contains("newest"));
        server.shutdown();
    }

    /// By a command, for example. The wait was for the time before.
    #[test]
    fn a_tab_that_is_shown_in_a_covered_window_is_read_at_once() {
        let (server, client, tab, _seen) = covered("shown-covered");
        waits_long(&tab);
        tab.set_shown(false);
        prints(&client, &tab, "while-hidden");
        assert!(!tab.snapshot().text().contains("while-hidden"));
        tab.set_shown(true);
        until("its screen", || {
            tab.snapshot().text().contains("while-hidden")
        });
        server.shutdown();
    }

    /// The state reader can have looked just before. From now on it is the one
    /// to read the state of the tab in view.
    #[test]
    fn a_window_that_is_not_seen_any_more_wakes_the_state_reader() {
        let (server, _client, tab, seen) = covered("wakes-state");
        for says in [true, false] {
            let shared = Arc::clone(&tab.readers.shared);
            let (tell, waits) = std::sync::mpsc::channel();
            let waiter = thread::spawn(move || {
                let work = lock(&shared.work);
                tell.send(()).unwrap();
                let end = shared.changed.wait_timeout(work, Duration::from_secs(2));
                !end.unwrap().1.timed_out()
            });
            waits.recv().unwrap();
            // The waiter gives the lock back only when it waits.
            drop(lock(&tab.readers.shared.work));
            seen.set(says);
            assert!(waiter.join().unwrap(), "seen: {says}");
        }
        server.shutdown();
    }

    /// macOS can be wrong, or its message can be lost.
    #[test]
    fn a_key_shows_that_the_window_is_in_use() {
        let (server, _client, tab, seen) = covered("in-use");
        let unseen = || lock(&tab.readers.shared.work).unseen;
        assert!(unseen());
        tab.write_user(b"a").unwrap();
        assert!(!unseen(), "a key");
        // Until macOS says it again.
        seen.set(false);
        assert!(unseen());
        tab.scroll(1);
        assert!(!unseen(), "the wheel");
        seen.set(false);
        // A command types too, and nobody looks.
        tab.send_control_input("b", false).unwrap();
        assert!(unseen(), "a command");
        server.shutdown();
    }

    /// Such as the sampler, which would else go on as if nobody looks (#453).
    #[test]
    fn a_key_tells_everybody_that_the_window_is_in_use() {
        let (server, _client, tab, seen) = covered("in-use-told");
        let last = Arc::new(AtomicBool::new(true));
        let heard = Arc::clone(&last);
        seen.tell(move |seen| heard.store(seen, Ordering::SeqCst));
        assert!(!last.load(Ordering::SeqCst));
        tab.write_user(b"a").unwrap();
        assert!(last.load(Ordering::SeqCst), "only the readers heard it");
        server.shutdown();
    }

    /// No reader has or gets a question for the tab.
    fn is_quiet(readers: &Readers, id: SessionId) -> bool {
        let work = lock(&readers.shared.work);
        let tab = &work.tabs[&id];
        !(tab.state_due || tab.state_asked || tab.screen_due || tab.screen_asked)
    }

    /// Each build of the view says of every tab whether it is shown.
    #[test]
    fn a_tab_that_stays_shown_or_hidden_does_not_wait_for_the_readers() {
        let (server, _client, readers, tab) = attached("stays");
        let live = in_window(tab);
        for shown in [true, false] {
            live.set_visible(shown);
            let shared = Arc::clone(&readers.shared);
            let (tell, is_held) = std::sync::mpsc::channel();
            let (go, held) = std::sync::mpsc::channel::<()>();
            let holder = thread::spawn(move || {
                let _work = lock(&shared.work);
                tell.send(()).unwrap();
                let _ = held.recv_timeout(Duration::from_secs(1));
            });
            is_held.recv().unwrap();
            let start = Instant::now();
            live.set_visible(shown);
            let took = start.elapsed();
            let _ = go.send(());
            holder.join().unwrap();
            assert!(took < Duration::from_millis(500), "shown {shown}: {took:?}");
        }
        server.shutdown();
    }

    #[test]
    fn a_tab_wakes_the_readers_only_when_it_has_something_to_read() {
        let (server, _client, readers, tab) = attached("work");
        let id = tab.id;
        let live = in_window(tab);
        until("the first reads", || is_quiet(&readers, id));
        let wakes = |act: &dyn Fn()| {
            let shared = Arc::clone(&readers.shared);
            let (tell, waits) = std::sync::mpsc::channel();
            let waiter = thread::spawn(move || {
                let work = lock(&shared.work);
                tell.send(()).unwrap();
                let (_work, end) = shared
                    .changed
                    .wait_timeout(work, Duration::from_millis(500))
                    .unwrap();
                !end.timed_out()
            });
            waits.recv().unwrap();
            // The waiter gives the lock back only when it waits.
            drop(lock(&readers.shared.work));
            act();
            waiter.join().unwrap()
        };
        assert!(!wakes(&|| live.set_visible(true)), "shown without news");
        assert!(!wakes(&|| live.set_visible(false)), "hidden without news");
        // The state of a hidden tab is read, and its screen waits.
        readers.mark(id);
        until("the state", || {
            let work = lock(&readers.shared.work);
            let tab = &work.tabs[&id];
            tab.screen_due && !tab.state_due && !tab.state_asked
        });
        assert!(wakes(&|| live.set_visible(true)), "shown with news");
        until("the screen", || is_quiet(&readers, id));
        server.shutdown();
    }

    #[test]
    fn a_shown_tab_gets_its_screens_after_a_broken_subscription_and_attached_again() {
        let (server, client, readers, tab) = attached("again-shown");
        let id = tab.id;
        let push = Arc::clone(&readers);
        let listener = Listener::start(&client, &readers, std::process::id(), move |message| {
            if let DaemonPush::Wake { session_id } = message {
                push.mark(session_id);
            }
        })
        .unwrap();
        until("a subscription", || lock(&listener.0.now).0.is_some());
        let types = |live: &crate::live::Live, text: &str| {
            client.write_user(id, text.as_bytes()).unwrap();
            until(text, || live.transport().snapshot().text().contains(text));
        };
        let live = in_window(tab);
        live.set_visible(true);
        types(&live, "first");
        let broken = lock(&listener.0.now).0.take().unwrap();
        broken.shutdown(Shutdown::Both).unwrap();
        until("a new subscription", || lock(&listener.0.now).0.is_some());
        live.set_visible(true);
        types(&live, "second");
        let info = client.status().unwrap().sessions.remove(0);
        let again =
            WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        let newer = in_window(again);
        newer.set_visible(true);
        drop(live);
        types(&newer, "third");
        drop(listener);
        server.shutdown();
    }

    /// The Claude id check types only when this number did not change.
    #[test]
    fn the_input_count_has_own_keys_at_once_and_those_of_others_later() {
        let (server, client, readers, tab) = attached("count");
        let start = tab.user_input_seq();
        tab.write_user(b"a").unwrap();
        assert_eq!(tab.user_input_seq(), start + 1);
        // One that is on its way was asked before the key; the next one not.
        until("the key is sent", || lock(&tab.mirror.typed).open == 0);
        let asked = readers.shared.asked.load(Ordering::Acquire);
        readers.mark(tab.id);
        until("a read", || lock(&tab.mirror.state).asked > asked);
        assert_eq!(tab.user_input_seq(), start + 1, "counted twice");
        client.write_user(tab.id, b"b").unwrap();
        readers.mark(tab.id);
        until("the key of another", || tab.user_input_seq() == start + 2);
        server.shutdown();
    }

    /// No reader hears of the key of the other client here.
    #[test]
    fn the_guard_before_a_resume_sees_a_key_that_no_read_has_seen() {
        let (server, client, _readers, tab) = attached("guard");
        until("the first read", || lock(&tab.mirror.state).asked > 0);
        let seq = tab.user_input_seq();
        assert!(crate::resume_once::untouched(&tab, seq));
        client.write_user(tab.id, b"b").unwrap();
        assert_eq!(tab.user_input_seq(), seq, "read already");
        assert!(!crate::resume_once::untouched(&tab, seq));
        server.shutdown();
    }

    #[test]
    fn the_guard_before_a_resume_refuses_without_an_answer() {
        let (server, _client, _readers, tab) = attached("no-answer");
        let seq = tab.user_input_seq();
        server.shutdown();
        assert!(!crate::resume_once::untouched(&tab, seq));
    }

    /// The Claude id check of a restored tab: the count is compared when it is
    /// the turn of the line, not when the window asks for it.
    #[test]
    fn a_line_for_an_untouched_tab_is_not_typed_after_a_key_that_came_first() {
        let (server, client, _readers, tab) = attached("checked");
        let seq = tab.user_input_seq();
        let line = |text: &'static [u8]| {
            let (told, typed) = std::sync::mpsc::channel();
            let make: MakeSteps = Box::new(move |now| {
                let same = now.typed == seq;
                same.then(|| (Duration::ZERO, text.to_vec()))
                    .into_iter()
                    .collect()
            });
            tab.write_checked(9, make, Box::new(move |sent| told.send(sent).unwrap()))
                .unwrap();
            typed
        };
        // The window takes the line, and it waits behind a held copy.
        let (go, held) = std::sync::mpsc::channel::<()>();
        tab.hold_input(Box::new(move |_| {
            let _ = held.recv();
        }));
        let typed = line(b"resume-1\r");
        client.write_user(tab.id, b"l").unwrap();
        go.send(()).unwrap();
        assert!(!typed.recv().unwrap(), "typed after the key");
        assert!(!tab.tail_lines(5).concat().contains("resume"));
        server.shutdown();
    }

    fn message(text: String) -> Message {
        Message {
            text,
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: Default::default(),
            met: Default::default(),
        }
    }

    #[test]
    fn a_message_that_is_not_taken_has_the_right_reason() {
        let why = |answer| match answer {
            Answer::Not { why, .. } => why,
            Answer::Sent(_) => panic!("sent"),
        };
        let (server, _client, _readers, tab) = attached("full");
        let (go, held) = std::sync::mpsc::channel::<()>();
        tab.hold_input(Box::new(move |_| {
            let _ = held.recv();
        }));
        let limit = crate::terminal::INPUT_LIMIT;
        tab.write_user(&vec![b'a'; limit]).unwrap();
        assert_eq!(why(tab.deliver(message("hi".into()))), Why::Full);
        assert!(Why::Full.passes());
        drop(go);
        server.shutdown();

        let (server, _client, _readers, tab) = attached("lost");
        server.shutdown();
        assert_eq!(why(tab.deliver(message("hi".into()))), Why::NoAnswer);
    }

    /// It can send the same bytes as the key Up.
    #[test]
    fn the_wheel_does_not_make_a_half_written_line() {
        let (server, _client, _readers, tab) = attached("wheel");
        let half = || {
            assert!(tab.input.flush(Instant::now() + Duration::from_secs(10)));
            tab.input.half_written()
        };
        tab.write_wheel(b"\x1b[A").unwrap();
        assert!(!half());
        tab.write_user(b"\x1b[A").unwrap();
        assert!(half());
        tab.write_wheel(b"\x1b[B").unwrap();
        assert!(half());
        server.shutdown();
    }

    /// The window hears of a program a little later than rustermd.
    #[test]
    fn a_message_for_a_program_that_the_window_does_not_know_yet_is_handed_back() {
        // One that asks something is the one that the message has met.
        for (state, met) in [
            (Some("idle"), None),
            (Some("blocked"), Some("codex")),
            (None, None),
        ] {
            let reports = state.is_some();
            let (server, client, _readers, tab) = attached(&format!("late-{state:?}"));
            let id = tab.id;
            let tab: Arc<dyn SessionTransport> = Arc::new(tab);
            let live = crate::live::Live::from_transport(
                id,
                Arc::default(),
                Arc::default(),
                Arc::default(),
                Arc::clone(&tab),
                surface_platform::Clipboard::memory(),
            );
            let (go, held) = std::sync::mpsc::channel::<()>();
            tab.hold_input(Box::new(move |_| {
                let _ = held.recv();
            }));
            let call = crate::control::Call::default();
            let (_, fate) = live
                .send_control_input("hello", true, false, &call)
                .unwrap();
            if let Some(state) = state {
                let line = format!("\x1b]7501;app=codex:state={state}\x07\r");
                client.write_user(id, line.as_bytes()).unwrap();
                let end = Instant::now() + Duration::from_secs(20);
                while client.program_status(id).unwrap().status.is_none() {
                    assert!(Instant::now() < end, "no report");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            drop(go);
            let fate = fate.recv_timeout(Duration::from_secs(20)).unwrap();
            let handed_back = match &fate {
                crate::live::Fate::HandedBack(by) => Some(by.get().map(String::as_str)),
                _ => None,
            };
            assert_eq!(handed_back, reports.then_some(met));
            assert!(tab.flush(Instant::now() + Duration::from_secs(20)));
            let count = client.program_status(id).unwrap().user_input_seq;
            assert_eq!(
                count,
                if reports { 1 } else { 2 },
                "the report, or the text"
            );
            server.shutdown();
        }
    }

    /// One message for several tabs: each has its own program.
    #[test]
    fn each_tab_remembers_the_program_of_a_message_on_its_own() {
        let message = message("hello".into());
        let finish = |to: &Arc<dyn SessionTransport>, met: Met| {
            let (tell, fate) = std::sync::mpsc::channel();
            tell.send(crate::live::Fate::HandedBack(met)).unwrap();
            let (to, fate) = (Arc::clone(to), Some(fate));
            let post = crate::Post { to, bytes: 0, fate };
            post.finish(&message).unwrap().unwrap()
        };
        let (server, direct, _readers, tab) = attached("met");
        let id = tab.id;
        let typed = || direct.program_status(id).unwrap().user_input_seq;
        let tab: Arc<dyn SessionTransport> = Arc::new(tab);
        // This tab showed Claude Code when the window looked at it.
        let met = Met::default();
        met.set("claude-code".into()).unwrap();
        let why = finish(&tab, met).reason().unwrap();
        assert!(why.contains("the program has ended"), "{why}");
        assert_eq!(typed(), 0);

        // This one meets its program while the message waits.
        let (other, client, _readers, agent) = attached("met-later");
        let codex = agent.id;
        let agent: Arc<dyn SessionTransport> = Arc::new(agent);
        // An agent whose box is not read: the tab runs `cat`, which draws none,
        // and a `codex` without its box gets no message.
        client
            .write_user(codex, b"\x1b]7501;app=other-agent:state=idle\x07\r")
            .unwrap();
        let reported = || client.program_status(codex).unwrap().status.is_some();
        until("report", reported);
        agent.write_user(b"half").unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(400));
                agent.write_user(b"\r").unwrap();
            });
            assert!(matches!(finish(&agent, Met::default()), Answer::Sent(_)));
        });
        // For the first one a new message has met nothing.
        assert!(matches!(finish(&tab, Met::default()), Answer::Sent(_)));
        assert_eq!(typed(), 2, "the text and Enter");
        server.shutdown();
        other.shutdown();
    }

    /// The same with the check of the window itself.
    #[test]
    fn type_untouched_types_only_when_the_user_has_typed_nothing() {
        for touched in [true, false] {
            let (server, client, _readers, tab) = attached(&format!("untouched-{touched}"));
            let (id, seq) = (tab.id, tab.user_input_seq());
            let tab: Arc<dyn SessionTransport> = Arc::new(tab);
            let live = crate::live::Live::from_transport(
                id,
                Arc::default(),
                Arc::default(),
                Arc::default(),
                Arc::clone(&tab),
                surface_platform::Clipboard::memory(),
            );
            let (go, held) = std::sync::mpsc::channel::<()>();
            tab.hold_input(Box::new(move |_| {
                let _ = held.recv();
            }));
            let (told, typed) = std::sync::mpsc::channel();
            let done = Box::new(move |sent| told.send(sent).unwrap());
            live.type_untouched("resume-1\r".into(), seq, done);
            if touched {
                client.write_user(id, b"l").unwrap();
            }
            go.send(()).unwrap();
            assert_eq!(typed.recv().unwrap(), !touched);
            let count = client.program_status(id).unwrap().user_input_seq;
            assert_eq!(count, 1, "the key or the line, not both");
            server.shutdown();
        }
    }

    #[test]
    fn a_line_for_an_untouched_tab_is_typed_and_told() {
        let (server, client, _readers, tab) = attached("untouched");
        let (told, typed) = std::sync::mpsc::channel();
        let make: MakeSteps =
            Box::new(|now| vec![(Duration::ZERO, format!("seq-{}\r", now.typed).into())]);
        tab.write_checked(9, make, Box::new(move |sent| told.send(sent).unwrap()))
            .unwrap();
        assert!(typed.recv().unwrap());
        until("the line", || {
            client
                .tail_lines(tab.id, 5)
                .unwrap()
                .concat()
                .contains("seq-0")
        });
        // A tab that closes first tells it too: the answer is dropped.
        let (told, typed) = std::sync::mpsc::channel::<bool>();
        tab.hold_input(Box::new(|stop| {
            while !stop() {
                thread::sleep(Duration::from_millis(5));
            }
        }));
        let make: MakeSteps = Box::new(|_| vec![(Duration::ZERO, b"late".to_vec())]);
        tab.write_checked(4, make, Box::new(move |sent| told.send(sent).unwrap()))
            .unwrap();
        tab.terminate();
        assert!(typed.recv().is_err());
        server.shutdown();
    }

    /// No tab changes here, so no reader asks and finds out.
    #[test]
    fn the_end_of_rustermd_is_known_without_a_question() {
        let (server, client, readers, tab) = attached("end");
        until("the first read", || lock(&tab.mirror.state).asked > 0);
        let subscription = Listener::start(&client, &readers, std::process::id(), |_| {}).unwrap();
        until("a subscription", || lock(&subscription.0.now).0.is_some());
        assert!(!readers.lost());
        server.shutdown();
        until("the end", || readers.lost());
        drop(subscription);
    }

    #[test]
    fn a_write_that_failed_does_not_hide_a_later_one_of_another() {
        let (server, client, readers, tab) = attached("failed");
        let start = tab.user_input_seq();
        let quiet = || {
            let work = lock(&readers.shared.work);
            let tab = &work.tabs[&tab.id];
            !(tab.state_due || tab.state_asked || tab.screen_due || tab.screen_asked)
        };
        until("the first reads", quiet);
        // As a write that never arrived.
        tab.mirror.input_starts(1);
        tab.mirror.input_ends(false);
        assert_eq!(tab.user_input_seq(), start + 1);
        readers.mark(tab.id);
        until("the true number", || tab.user_input_seq() == start);
        client.write_user(tab.id, b"b").unwrap();
        readers.mark(tab.id);
        until("the key of another", || tab.user_input_seq() == start + 1);
        server.shutdown();
    }

    struct PrivateSockDir {
        dir: PathBuf,
        socket: PathBuf,
    }

    impl PrivateSockDir {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = (0..64)
                .find_map(|_| {
                    let n = SEQ.fetch_add(1, Ordering::Relaxed);
                    let d =
                        PathBuf::from(format!("/tmp/rt-wt-hi-{}-{label}-{n}", std::process::id()));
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

    fn attached_capture(
        label: &str,
        init_seq: &str,
    ) -> (
        PrivateSockDir,
        PathBuf,
        DaemonServer,
        Arc<DaemonClient>,
        Arc<Readers>,
        WindowTransport,
    ) {
        let priv_dir = PrivateSockDir::new(label);
        let capture = priv_dir.dir.join("got.bin");
        let ready = priv_dir.dir.join("ready");
        let script =
            format!("stty raw -echo; printf '{init_seq}'; printf R > \"$2\"; exec cat > \"$1\"");
        let mut options = SpawnOptions::new("/bin/sh", &priv_dir.dir).args([
            "-c",
            &script,
            "_",
            capture.to_str().expect("utf8 capture path"),
            ready.to_str().expect("utf8 ready path"),
        ]);
        crate::home::Alone::alone(&mut options);
        options
            .env
            .push(("HOME".into(), priv_dir.dir.clone().into()));
        options
            .env
            .push(("TMPDIR".into(), priv_dir.dir.clone().into()));
        options.env.push(("PATH".into(), "/usr/bin:/bin".into()));
        let server = DaemonServer::start(&priv_dir.socket).unwrap();
        let client = Arc::new(DaemonClient::connect(&priv_dir.socket).unwrap());
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let info = client.spawn_session(request).unwrap();
        until("capture child ready", || ready.exists());
        let readers = Readers::start(&client, || {}, |_| {}).unwrap();
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        (priv_dir, capture, server, client, readers, tab)
    }

    #[test]
    fn live_paste_text_updates_user_input_seq_and_respects_bracketed_mode() {
        let (_priv_dir, capture, server, client, readers, tab) =
            attached_capture("live-paste", "\\033[?2004h");
        let id = tab.id;
        tab.set_shown(true);
        until("bracketed paste mode visible", || {
            tab.is_current() && is_quiet(&readers, id) && tab.snapshot().bracketed_paste
        });
        let tab = Arc::new(tab);
        let live = crate::live::Live::from_transport(
            id,
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::clone(&tab) as Arc<dyn SessionTransport>,
            surface_platform::Clipboard::memory(),
        );
        let seq_before = client.program_status(id).unwrap().user_input_seq;

        live.paste_text(Some("hi".into()), None);
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        until("captured bracketed paste", || {
            std::fs::read(&capture).is_ok_and(|b| !b.is_empty())
        });

        let got = std::fs::read(&capture).unwrap();
        let seq_after = client.program_status(id).unwrap().user_input_seq;
        let win_half_before_enter = tab.input.half_written();
        let daemon_half_before_enter = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();

        tab.write_user(b"\r").unwrap();
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        let win_half_after_enter = tab.input.half_written();
        let daemon_half_after_enter = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();
        server.shutdown();

        assert_eq!(
            got, b"\x1b[200~hi\x1b[201~",
            "Live::paste_text must deliver exact bracketed paste bytes once (got {got:?})"
        );
        assert_eq!(
            seq_after,
            seq_before + 1,
            "human Live::paste_text must increment user_input_seq (before={seq_before}, after={seq_after})"
        );
        assert!(
            win_half_before_enter && daemon_half_before_enter,
            "human paste without Enter must mark half_written true on window ({win_half_before_enter}) and daemon ({daemon_half_before_enter})"
        );
        assert!(
            !win_half_after_enter && !daemon_half_after_enter,
            "human Enter after paste must clear half_written on window ({win_half_after_enter}) and daemon ({daemon_half_after_enter})"
        );
    }

    #[test]
    fn live_key_on_stale_mirror_encodes_app_cursor_and_updates_seq() {
        let (_priv_dir, capture, server, client, readers, tab) =
            attached_capture("stale-key", "\\033[?1h");
        let id = tab.id;
        tab.set_shown(true);
        until("initial current screen with app cursor", || {
            tab.is_current()
                && is_quiet(&readers, id)
                && client.snapshot(id).unwrap().application_cursor
        });
        waits_long(&tab);
        let tab = Arc::new(tab);
        let seq_before = client.program_status(id).unwrap().user_input_seq;

        // Mutate mirror to stale application_cursor=false BEFORE constructing
        // Live so Live::shown does not retain the old Arc's true value.
        let screen = lock(&tab.mirror.screen);
        let mut stale_snap = (**screen).clone();
        stale_snap.application_cursor = false;
        drop(screen);
        *lock(&tab.mirror.screen) = Arc::new(stale_snap);
        tab.mirror.old.store(true, Ordering::Release);
        assert!(
            !tab.snapshot().application_cursor && client.snapshot(id).unwrap().application_cursor,
            "mirror application_cursor (false) must differ from daemon (true)"
        );
        assert!(!tab.is_current(), "mirror must be stale before sending key");

        let live = crate::live::Live::from_transport(
            id,
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::clone(&tab) as Arc<dyn SessionTransport>,
            surface_platform::Clipboard::memory(),
        );
        let screen = lock(&tab.mirror.screen);
        tab.mirror.old.store(true, Ordering::Release);
        assert!(!tab.is_current(), "mirror must stay stale when sending key");
        let press = surface_app::KeyPress::new(
            surface_app::Key::ArrowUp,
            surface_app::Modifiers::default(),
        );
        let send = live.key(&press).expect("ArrowUp must produce a key action");
        send();
        drop(screen);

        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            got = std::fs::read(&capture).unwrap_or_default();
            if !got.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let seq_after = client.program_status(id).unwrap().user_input_seq;
        server.shutdown();

        assert_eq!(
            got, b"\x1bOA",
            "stale-mirror ArrowUp must re-check terminal mode and send SS3 A once (got {got:?})"
        );
        assert_eq!(
            seq_after,
            seq_before + 1,
            "human stale-mirror key must increment user_input_seq (before={seq_before}, after={seq_after})"
        );
    }

    #[test]
    fn human_mixed_inputs_while_loop_holds_lock_replay_once_in_order_and_track_half_written() {
        let (_priv_dir, capture, server, client, readers, tab) =
            attached_capture("held-mixed", "\\033[?2004h\\033[?1h");
        let id = tab.id;
        tab.set_shown(true);
        until("bracketed paste and app cursor ready", || {
            tab.is_current()
                && is_quiet(&readers, id)
                && tab.snapshot().bracketed_paste
                && client.snapshot(id).unwrap().application_cursor
        });
        waits_long(&tab);
        let tab = Arc::new(tab);
        let seq_before = client.program_status(id).unwrap().user_input_seq;

        // Mutate mirror to stale application_cursor=false BEFORE constructing
        // Live so Live::shown does not retain the old Arc's true value.
        {
            let mut screen = lock(&tab.mirror.screen);
            Arc::make_mut(&mut *screen).application_cursor = false;
            tab.mirror.old.store(true, Ordering::Release);
        }
        assert!(
            !tab.snapshot().application_cursor && client.snapshot(id).unwrap().application_cursor,
            "mirror application_cursor (false) must differ from daemon (true)"
        );
        assert!(
            !tab.is_current(),
            "mirror must be stale before creating Live"
        );

        let live = crate::live::Live::from_transport(
            id,
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::clone(&tab) as Arc<dyn SessionTransport>,
            surface_platform::Clipboard::memory(),
        );

        let held = server
            .state()
            .try_acquire_loop_delivery_lock(id)
            .expect("acquire loop delivery lock");

        // 1. Normal human key H
        tab.write_user(b"H").unwrap();
        // 2. Human paste_text
        live.paste_text(Some("hi".into()), None);
        // 3. Stale-mirror ArrowUp while mirror remains stale with application_cursor=false
        {
            let screen = lock(&tab.mirror.screen);
            tab.mirror.old.store(true, Ordering::Release);
            assert!(!tab.is_current(), "mirror must be stale before ArrowUp");
            let press = surface_app::KeyPress::new(
                surface_app::Key::ArrowUp,
                surface_app::Modifiers::default(),
            );
            let send = live.key(&press).expect("ArrowUp must produce a key action");
            send();
            drop(screen);
        }
        // 4. Normal human key T
        tab.write_user(b"T").unwrap();

        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        let during_bytes = std::fs::read(&capture).unwrap_or_default();
        let seq_during = client.program_status(id).unwrap().user_input_seq;

        // Release loop delivery lock -> buffered human inputs must replay in order once.
        drop(held);

        let expected = b"H\x1b[200~hi\x1b[201~\x1bOAT";
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            got = std::fs::read(&capture).unwrap_or_default();
            if got.len() >= expected.len() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let win_half_before_enter = tab.input.half_written();
        let daemon_half_before_enter = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();

        tab.write_user(b"\r").unwrap();
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        let win_half_after_enter = tab.input.half_written();
        let daemon_half_after_enter = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();
        server.shutdown();

        assert!(
            during_bytes.is_empty(),
            "no human bytes may reach PTY while loop holds delivery lock (got {during_bytes:?})"
        );
        assert_eq!(
            seq_during,
            seq_before + 4,
            "all 4 human inputs must bump user_input_seq while buffered (before={seq_before}, during={seq_during})"
        );
        assert_eq!(
            got, expected,
            "buffered human inputs must replay exactly once and in exact order after unlock (got {got:?})"
        );
        assert!(
            win_half_before_enter && daemon_half_before_enter,
            "half_written must be true on both window ({win_half_before_enter}) and daemon ({daemon_half_before_enter}) before Enter"
        );
        assert!(
            !win_half_after_enter && !daemon_half_after_enter,
            "half_written must be false on both window ({win_half_after_enter}) and daemon ({daemon_half_after_enter}) after Enter"
        );
    }

    #[test]
    fn stale_mirror_key_while_blocked_keeps_half_written_false() {
        let (_priv_dir, capture, server, client, readers, tab) = attached_capture(
            "blk-key-f",
            "\\033[?1h\\033]7501;app=claude-code:state=blocked:kind=permission\\007",
        );
        let id = tab.id;
        tab.set_shown(true);
        until("blocked status and app cursor ready", || {
            tab.is_current()
                && is_quiet(&readers, id)
                && client.snapshot(id).unwrap().application_cursor
                && tab
                    .program_status()
                    .1
                    .is_some_and(|s| s.state == crate::terminal::State::Blocked)
        });
        waits_long(&tab);
        let tab = Arc::new(tab);
        let win_half_before = tab.input.half_written();
        let daemon_half_before = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();

        // Force stale mirror with application_cursor=false BEFORE creating Live.
        {
            let mut screen = lock(&tab.mirror.screen);
            Arc::make_mut(&mut *screen).application_cursor = false;
            tab.mirror.old.store(true, Ordering::Release);
        }
        assert!(
            !tab.snapshot().application_cursor && client.snapshot(id).unwrap().application_cursor
        );
        assert!(!tab.is_current());

        let live = crate::live::Live::from_transport(
            id,
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::clone(&tab) as Arc<dyn SessionTransport>,
            surface_platform::Clipboard::memory(),
        );
        let press = surface_app::KeyPress::new(
            surface_app::Key::ArrowUp,
            surface_app::Modifiers::default(),
        );
        let send = live.key(&press).expect("ArrowUp must produce a key action");
        send();
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));

        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            got = std::fs::read(&capture).unwrap_or_default();
            if !got.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let win_half_after = tab.input.half_written();
        let daemon_half_after = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();
        server.shutdown();

        assert_eq!(got, b"\x1bOA", "must deliver SS3 A once (got {got:?})");
        assert!(
            !win_half_before && !daemon_half_before,
            "precondition: half_written must start false (win={win_half_before}, daemon={daemon_half_before})"
        );
        assert!(
            !win_half_after && !daemon_half_after,
            "stale-mirror key while OSC Blocked must keep half_written false (win={win_half_after}, daemon={daemon_half_after})"
        );
    }

    #[test]
    fn stale_mirror_enter_while_blocked_preserves_existing_half_written_true() {
        let priv_dir = PrivateSockDir::new("blk-key-t");
        let capture = priv_dir.dir.join("got.bin");
        let ready = priv_dir.dir.join("ready");
        let script = "stty raw -echo; printf '\\033[?1h'; printf R > \"$2\"; IFS= read -r -n 1 byte; printf '%s' \"$byte\" > \"$1\"; printf '\\033]7501;app=claude-code:state=blocked:kind=permission\\007'; exec /bin/cat >> \"$1\"";
        let mut options = SpawnOptions::new("/bin/bash", &priv_dir.dir).args([
            "--noprofile",
            "--norc",
            "-c",
            script,
            "_",
            capture.to_str().expect("utf8 capture path"),
            ready.to_str().expect("utf8 ready path"),
        ]);
        crate::home::Alone::alone(&mut options);
        options
            .env
            .push(("HOME".into(), priv_dir.dir.clone().into()));
        options
            .env
            .push(("TMPDIR".into(), priv_dir.dir.clone().into()));
        options.env.push(("PATH".into(), "/usr/bin:/bin".into()));
        let server = DaemonServer::start(&priv_dir.socket).unwrap();
        let client = Arc::new(DaemonClient::connect(&priv_dir.socket).unwrap());
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let info = client.spawn_session(request).unwrap();
        let readers = Readers::start(&client, || {}, |_| {}).unwrap();
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        let id = tab.id;
        tab.set_shown(true);

        let diag = |stage: &str, tab: &WindowTransport| {
            let cap = std::fs::read(&capture).unwrap_or_default();
            let d_stat = client.program_status(id).ok().and_then(|s| s.status);
            let w_stat = tab.program_status().1;
            let quiet = is_quiet(&readers, id);
            let w_half = tab.input.half_written();
            let d_half = server
                .state()
                .get_transport(id)
                .map(|t| t.user_half_written());
            format!(
                "stage={stage}: capture={cap:?}, daemon={d_stat:?}, window={w_stat:?}, quiet={quiet}, win_half={w_half}, daemon_half={d_half:?}"
            )
        };

        let ready_dl = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < ready_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "{}", diag("ready", &tab));

        let init_dl = Instant::now() + Duration::from_secs(3);
        while !(tab.is_current()
            && is_quiet(&readers, id)
            && client.snapshot(id).unwrap().application_cursor)
            && Instant::now() < init_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            tab.is_current()
                && is_quiet(&readers, id)
                && client.snapshot(id).unwrap().application_cursor,
            "{}",
            diag("init_app_cursor", &tab)
        );

        // Stage 1: send single real byte `x` and prove capture == b"x".
        tab.write_user(b"x").unwrap();
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        let x_dl = Instant::now() + Duration::from_secs(3);
        while std::fs::read(&capture).unwrap_or_default() != b"x" && Instant::now() < x_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read(&capture).unwrap_or_default(),
            b"x",
            "{}",
            diag("captured_x", &tab)
        );

        // Stage 2: confirm real OSC Blocked on daemon, then sync window mirror.
        let d_blk_dl = Instant::now() + Duration::from_secs(3);
        while !client
            .program_status(id)
            .unwrap()
            .status
            .is_some_and(|s| s.state == crate::terminal::State::Blocked)
            && Instant::now() < d_blk_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            client
                .program_status(id)
                .unwrap()
                .status
                .is_some_and(|s| s.state == crate::terminal::State::Blocked),
            "{}",
            diag("daemon_blocked", &tab)
        );
        tab.sync_state().unwrap();
        assert!(
            tab.program_status()
                .1
                .is_some_and(|s| s.state == crate::terminal::State::Blocked),
            "{}",
            diag("window_blocked", &tab)
        );
        let q_dl = Instant::now() + Duration::from_secs(3);
        while !is_quiet(&readers, id) && Instant::now() < q_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(is_quiet(&readers, id), "{}", diag("window_quiet", &tab));

        waits_long(&tab);
        let tab = Arc::new(tab);
        let win_half_before = tab.input.half_written();
        let daemon_half_before = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();

        // Force stale mirror with application_cursor=false BEFORE creating Live.
        {
            let mut screen = lock(&tab.mirror.screen);
            Arc::make_mut(&mut *screen).application_cursor = false;
            tab.mirror.old.store(true, Ordering::Release);
            assert!(
                !screen.application_cursor && client.snapshot(id).unwrap().application_cursor,
                "{}",
                diag("mirror_mismatch", &tab)
            );
            assert!(!tab.is_current(), "{}", diag("mirror_stale", &tab));
        }

        let live = crate::live::Live::from_transport(
            id,
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::clone(&tab) as Arc<dyn SessionTransport>,
            surface_platform::Clipboard::memory(),
        );
        // Hold screen lock across old=true, !is_current(), live.key(), and send()
        // so background reader cannot clear old=false in between.
        {
            let screen = lock(&tab.mirror.screen);
            tab.mirror.old.store(true, Ordering::Release);
            assert!(!tab.is_current(), "{}", diag("mirror_stale_send", &tab));
            let press = surface_app::KeyPress::new(
                surface_app::Key::Enter,
                surface_app::Modifiers::default(),
            );
            let send = live.key(&press).expect("Enter must produce a key action");
            send();
            drop(screen);
        }
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));

        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            got = std::fs::read(&capture).unwrap_or_default();
            if got.len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let win_half_after = tab.input.half_written();
        let daemon_half_after = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();
        server.shutdown();

        assert_eq!(got, b"x\r", "must deliver x then Enter once (got {got:?})");
        assert!(
            win_half_before && daemon_half_before,
            "precondition: half_written must start true (win={win_half_before}, daemon={daemon_half_before})"
        );
        assert!(
            win_half_after && daemon_half_after,
            "answering OSC Blocked with stale-mirror Enter must NOT clear existing half_written (win={win_half_after}, daemon={daemon_half_after})"
        );
    }

    #[test]
    fn normal_enter_after_leaving_blocked_clears_half_written() {
        let priv_dir = PrivateSockDir::new("blk-leave");
        let capture = priv_dir.dir.join("got.bin");
        let ready = priv_dir.dir.join("ready");
        let gate = priv_dir.dir.join("idle-gate");
        let script = "stty raw -echo; printf '\\033[?1h'; printf R > \"$2\"; IFS= read -r -n 1 byte; printf '%s' \"$byte\" > \"$1\"; printf '\\033]7501;app=claude-code:state=blocked:kind=permission\\007'; i=0; while [ ! -f \"$3\" ] && [ \"$i\" -lt 1000 ]; do i=$((i+1)); sleep 0.01; done; printf '\\033]7501;app=claude-code:state=idle\\007'; exec /bin/cat >> \"$1\"";
        let mut options = SpawnOptions::new("/bin/bash", &priv_dir.dir).args([
            "--noprofile",
            "--norc",
            "-c",
            script,
            "_",
            capture.to_str().expect("utf8 capture path"),
            ready.to_str().expect("utf8 ready path"),
            gate.to_str().expect("utf8 gate path"),
        ]);
        crate::home::Alone::alone(&mut options);
        options
            .env
            .push(("HOME".into(), priv_dir.dir.clone().into()));
        options
            .env
            .push(("TMPDIR".into(), priv_dir.dir.clone().into()));
        options.env.push(("PATH".into(), "/usr/bin:/bin".into()));
        let server = DaemonServer::start(&priv_dir.socket).unwrap();
        let client = Arc::new(DaemonClient::connect(&priv_dir.socket).unwrap());
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let info = client.spawn_session(request).unwrap();
        let readers = Readers::start(&client, || {}, |_| {}).unwrap();
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        let id = tab.id;
        tab.set_shown(true);

        let diag = |stage: &str, tab: &WindowTransport| {
            let cap = std::fs::read(&capture).unwrap_or_default();
            let d_stat = client.program_status(id).ok().and_then(|s| s.status);
            let w_stat = tab.program_status().1;
            let quiet = is_quiet(&readers, id);
            let w_half = tab.input.half_written();
            let d_half = server
                .state()
                .get_transport(id)
                .map(|t| t.user_half_written());
            format!(
                "stage={stage}: capture={cap:?}, daemon={d_stat:?}, window={w_stat:?}, quiet={quiet}, win_half={w_half}, daemon_half={d_half:?}"
            )
        };

        let ready_dl = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < ready_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "{}", diag("ready", &tab));

        let init_dl = Instant::now() + Duration::from_secs(3);
        while !(tab.is_current() && is_quiet(&readers, id)) && Instant::now() < init_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            tab.is_current() && is_quiet(&readers, id),
            "{}",
            diag("init", &tab)
        );

        // Stage 1: send `x` and prove capture == b"x".
        tab.write_user(b"x").unwrap();
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        let x_dl = Instant::now() + Duration::from_secs(3);
        while std::fs::read(&capture).unwrap_or_default() != b"x" && Instant::now() < x_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read(&capture).unwrap_or_default(),
            b"x",
            "{}",
            diag("captured_x", &tab)
        );

        // Stage 2: confirm real OSC Blocked on daemon AND synced to window, with both half_written == true.
        let d_blk_dl = Instant::now() + Duration::from_secs(3);
        while !client
            .program_status(id)
            .unwrap()
            .status
            .is_some_and(|s| s.state == crate::terminal::State::Blocked)
            && Instant::now() < d_blk_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            client
                .program_status(id)
                .unwrap()
                .status
                .is_some_and(|s| s.state == crate::terminal::State::Blocked),
            "{}",
            diag("daemon_blocked", &tab)
        );
        tab.sync_state().unwrap();
        assert!(
            tab.program_status()
                .1
                .is_some_and(|s| s.state == crate::terminal::State::Blocked),
            "{}",
            diag("window_blocked", &tab)
        );
        let win_half_blocked = tab.input.half_written();
        let daemon_half_blocked = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();
        assert!(
            win_half_blocked && daemon_half_blocked,
            "{}",
            diag("half_during_blocked", &tab)
        );

        // Stage 3: trigger real OSC Blocked -> Idle transition via private gate file.
        std::fs::write(&gate, b"go").unwrap();
        let d_idle_dl = Instant::now() + Duration::from_secs(3);
        while !client
            .program_status(id)
            .unwrap()
            .status
            .is_some_and(|s| s.state == crate::terminal::State::Idle)
            && Instant::now() < d_idle_dl
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            client
                .program_status(id)
                .unwrap()
                .status
                .is_some_and(|s| s.state == crate::terminal::State::Idle),
            "{}",
            diag("daemon_idle", &tab)
        );
        tab.sync_state().unwrap();
        assert!(
            tab.program_status()
                .1
                .is_some_and(|s| s.state == crate::terminal::State::Idle),
            "{}",
            diag("window_idle", &tab)
        );

        tab.write_user(b"\r").unwrap();
        assert!(tab.flush(Instant::now() + Duration::from_secs(5)));
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            got = std::fs::read(&capture).unwrap_or_default();
            if got.len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let win_half_after = tab.input.half_written();
        let daemon_half_after = server
            .state()
            .get_transport(id)
            .unwrap()
            .user_half_written();
        server.shutdown();

        assert_eq!(got, b"x\r");
        assert!(
            !win_half_after && !daemon_half_after,
            "normal Enter after leaving Blocked must clear half_written (win={win_half_after}, daemon={daemon_half_after})"
        );
    }

    fn spawn_cat_private(label: &str) -> (PrivateSockDir, DaemonServer, Arc<DaemonClient>, u64) {
        let priv_dir = PrivateSockDir::new(label);
        let server = DaemonServer::start(&priv_dir.socket).unwrap();
        let client = Arc::new(DaemonClient::connect(&priv_dir.socket).unwrap());
        let mut options = SpawnOptions::new("/bin/cat", &priv_dir.dir);
        crate::home::Alone::alone(&mut options);
        options
            .env
            .push(("HOME".into(), priv_dir.dir.clone().into()));
        options
            .env
            .push(("TMPDIR".into(), priv_dir.dir.clone().into()));
        options.env.push(("PATH".into(), "/usr/bin:/bin".into()));
        let request = SpawnSessionRequest::from_options("w".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;
        (priv_dir, server, client, id)
    }

    #[test]
    fn write_checked_steps_multi_step_bumps_wire_seq_per_nonempty_step() {
        let (_priv_dir, server, client, id) = spawn_cat_private("wcs-seq");
        let steps = vec![
            (Duration::ZERO, b"AB".to_vec()),
            (Duration::ZERO, Vec::new()),
            (Duration::ZERO, b"CD".to_vec()),
        ];
        client.write_checked_steps(id, &steps).unwrap();
        let status_seq = client.program_status(id).unwrap().user_input_seq;
        let info_seq = server.state().get_session_info(id).unwrap().user_input_seq;
        server.shutdown();

        assert_eq!(
            status_seq, 2,
            "ProgramStatusReply.user_input_seq must count each non-empty WriteCheckedSteps write (got {status_seq})"
        );
        assert_eq!(
            info_seq, 2,
            "SessionInfo.user_input_seq must match ProgramStatusReply (got {info_seq})"
        );
    }

    #[test]
    fn write_checked_steps_dual_wire_vs_internal_seq() {
        let (_priv_dir, capture, server, client, _readers, tab) = attached_capture("wcs-dual", "");
        let id = tab.id;
        let status_before = client.program_status(id).unwrap().user_input_seq;
        let session_before = client
            .status()
            .unwrap()
            .sessions
            .into_iter()
            .find(|s| s.id == id)
            .unwrap()
            .user_input_seq;
        let internal_before = server.state().get_transport(id).unwrap().user_input_seq();

        let steps = vec![
            (Duration::ZERO, b"AB".to_vec()),
            (Duration::ZERO, Vec::new()),
            (Duration::ZERO, b"CD".to_vec()),
        ];
        client.write_checked_steps(id, &steps).unwrap();

        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            got = std::fs::read(&capture).unwrap_or_default();
            if got.len() >= 4 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let status_after = client.program_status(id).unwrap().user_input_seq;
        let session_after = client
            .status()
            .unwrap()
            .sessions
            .into_iter()
            .find(|s| s.id == id)
            .unwrap()
            .user_input_seq;
        let internal_after = server.state().get_transport(id).unwrap().user_input_seq();
        server.shutdown();

        assert_eq!(got, b"ABCD", "PTY must receive exact b\"ABCD\" once");
        assert_eq!(
            status_after,
            status_before + 2,
            "ProgramStatusReply.user_input_seq must advance +2 (before={status_before}, after={status_after})"
        );
        assert_eq!(
            session_after,
            session_before + 2,
            "SessionInfo.user_input_seq from status() must advance +2 (before={session_before}, after={session_after})"
        );
        assert_eq!(
            internal_after, internal_before,
            "internal transport user_input_seq must stay +0 (before={internal_before}, after={internal_after})"
        );
    }

    #[test]
    fn send_control_input_never_bumps_wire_seq() {
        let (_priv_dir, server, client, id) = spawn_cat_private("ctl-seq");
        client.send_control_input(id, "loop-ctl", true).unwrap();
        let status_seq = client.program_status(id).unwrap().user_input_seq;
        let info_seq = server.state().get_session_info(id).unwrap().user_input_seq;
        server.shutdown();

        assert_eq!(
            status_seq, 0,
            "SendControlInput must NEVER bump ProgramStatusReply.user_input_seq"
        );
        assert_eq!(
            info_seq, 0,
            "SendControlInput must NEVER bump SessionInfo.user_input_seq"
        );
    }

    #[test]
    fn write_checked_steps_busy_never_bumps_wire_seq() {
        let (_priv_dir, server, client, id) = spawn_cat_private("wcs-busy-seq");
        let held = server
            .state()
            .try_acquire_loop_delivery_lock(id)
            .expect("acquire loop delivery lock");
        let res = client.write_checked_steps(id, &[(Duration::ZERO, b"XY".to_vec())]);
        let status_seq = client.program_status(id).unwrap().user_input_seq;
        let info_seq = server.state().get_session_info(id).unwrap().user_input_seq;
        drop(held);
        server.shutdown();

        assert!(res.is_err(), "busy WriteCheckedSteps must be rejected");
        assert_eq!(status_seq, 0, "busy rejection must not bump wire seq");
        assert_eq!(info_seq, 0, "busy rejection must not bump SessionInfo seq");
    }

    #[test]
    fn deliver_message_stale_met_returns_ended_not_nobox_and_zero_seq() {
        let (_priv_dir, server, client, id) = spawn_cat_private("stale-met");
        let met = Met::default();
        met.set("claude-code".into()).unwrap();
        let msg = Message {
            text: "hello".into(),
            paste: false,
            call: Default::default(),
            came: Instant::now(),
            whom: crate::deliver::For::Anyone,
            met,
        };
        let reply = client
            .deliver_message_checked(id, &msg, Some(0))
            .expect("deliver_message_checked RPC");
        let status_seq = client.program_status(id).unwrap().user_input_seq;
        let info_seq = server.state().get_session_info(id).unwrap().user_input_seq;
        server.shutdown();

        assert!(!reply.sent, "stale met must never send");
        assert_eq!(
            status_seq, 0,
            "rejected stale met must not bump ProgramStatusReply.user_input_seq"
        );
        assert_eq!(
            info_seq, 0,
            "rejected stale met must not bump SessionInfo.user_input_seq"
        );
        let ans = crate::daemon_client::answer_from_delivery_reply(reply);
        assert!(
            matches!(
                ans,
                Answer::Not {
                    why: Why::Ended,
                    stashed: false
                }
            ),
            "stale met on plain session must return Why::Ended, NOT NoBox (got {ans:?})"
        );
    }
}
