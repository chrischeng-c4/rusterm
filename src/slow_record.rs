//! Writes a line when the window, a key or a picture was late. What is in the
//! file and how it is measured: `docs/slow-record.md`.
//!
//! Nothing here takes a text that is made at run time, apart from the name of
//! a control method, which is looked up in a fixed list.

use std::cell::{Cell, RefCell};
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::key_look::{self, Sample};
use crate::names::CLI;
use crate::turn_count::Count;

/// What takes longer than this is late.
pub(crate) const LIMIT: Duration = Duration::from_millis(100);
/// The largest size of the file. There is one older file beside it.
pub(crate) const MOST_BYTES: u64 = 256 * 1024;
/// The largest size of the count of the turns.
pub(crate) const COUNT_MOST_BYTES: u64 = 1024 * 1024;
/// Lines that wait for the disk.
const MOST_WAITING: usize = 64;
/// Parts of a turn that a line names.
const MOST_PARTS: usize = 4;
/// A key after which the program prints nothing for so long has no picture.
const NO_PICTURE: Duration = Duration::from_secs(2);
/// A key press that is older is not the one that came now.
const MOST_BEFORE: Duration = Duration::from_secs(10);
/// How often the writer asks for the lock while the window has turns.
const LOOKS: Duration = Duration::from_secs(1);
/// What began so soon after the screen was found locked is not written. A look
/// can come later than [`LOOKS`].
const AFTER_LOCK: Duration = Duration::from_secs(2);

/// A late moment. Its names are from the code.
struct Line {
    stage: &'static str,
    began: Instant,
    ended: Instant,
    /// The time of day at `ended`.
    at: SystemTime,
    tab: Option<u64>,
    /// How long the thread of a turn really ran.
    cpu: Option<Duration>,
    times: Vec<(&'static str, Duration)>,
    /// The named parts of a turn.
    parts: Vec<(&'static str, Duration)>,
    lost: u64,
    /// Of a key to its picture: which key of the tab, and whether it is one
    /// that a program does not echo by its nature.
    of: Option<u64>,
    no_echo: bool,
    /// What the program did while the echo was late.
    was: Option<&'static str>,
}

/// A key to look after, when its echo is late.
struct Watch {
    times: Weak<Times>,
    tab: u64,
    key: u64,
    program: u32,
    due: Instant,
}

/// The first look at the program of a late key.
struct Look {
    /// Gone with the tab.
    times: Weak<Times>,
    tab: u64,
    key: u64,
    program: u32,
    at: Instant,
    sample: Sample,
}

/// What the writer hears.
enum News {
    Line(Box<Line>),
    /// A line of the count of the turns.
    Count(String),
    Watch(Watch),
    /// The window has turns again.
    Turns,
}

/// Whether the thread of the window has turns, for the writer.
#[derive(Default)]
struct Turns {
    /// One goes on.
    open: AtomicBool,
    /// One began since the writer looked last.
    began: AtomicBool,
    /// The writer waits for news only.
    asleep: AtomicBool,
}

struct Shared {
    news: SyncSender<News>,
    turns: Arc<Turns>,
    /// Lines that found no place since the last one that did.
    lost: AtomicU64,
    /// How often a turn ended while nobody could see the window.
    hides: AtomicU64,
    hidden: fn() -> bool,
    #[cfg(test)]
    open: Arc<AtomicU64>,
    /// How many first looks the writer keeps.
    #[cfg(test)]
    kept: Arc<AtomicU64>,
}

/// Has the records that this thread starts from now on ask `locked` whether
/// the screen is locked, and not macOS. A test must not depend on the screen.
#[doc(hidden)]
pub fn ask_for_the_lock(locked: fn() -> bool) {
    LOCKED.set(locked);
}

thread_local! {
    static LOCKED: Cell<fn() -> bool> = const { Cell::new(macos::is_locked) };
}

/// When the key was pressed that came at `came`, by the word of macOS.
pub(crate) fn pressed(came: Instant, since: Duration) -> Instant {
    let since = Some(since).filter(|since| *since <= MOST_BEFORE);
    since
        .and_then(|since| came.checked_sub(since))
        .unwrap_or(came)
}

/// The way to the file, for all threads.
#[derive(Clone)]
pub(crate) struct Record(Arc<Shared>);

impl Record {
    /// Nothing is written, and no file made, before something is late.
    pub(crate) fn start(file: PathBuf) -> Option<Self> {
        Self::with(file, macos::is_hidden, LOCKED.get())
    }

    /// `hidden` says whether the window cannot be seen now, and `locked`, which
    /// may take its time, the same of the whole screen.
    pub(crate) fn with(file: PathBuf, hidden: fn() -> bool, locked: fn() -> bool) -> Option<Self> {
        let (news, waiting) = sync_channel(MOST_WAITING);
        let turns = Arc::new(Turns {
            asleep: AtomicBool::new(true),
            ..Turns::default()
        });
        #[cfg(test)]
        let open = Arc::<AtomicU64>::default();
        #[cfg(test)]
        let kept = Arc::<AtomicU64>::default();
        let writer = Writer {
            file,
            locked,
            turns: Arc::clone(&turns),
            unseen: None,
            lost: 0,
            said: false,
            watched: Vec::new(),
            looks: Vec::new(),
            #[cfg(test)]
            open: Arc::clone(&open),
            #[cfg(test)]
            kept: Arc::clone(&kept),
        };
        let started = std::thread::Builder::new()
            .name("slow-record".into())
            .spawn(move || writer.run(&waiting));
        if let Err(error) = started {
            eprintln!("{CLI}: slow moments are not recorded: {error}");
            return None;
        }
        Some(Self(Arc::new(Shared {
            news,
            turns,
            lost: AtomicU64::new(0),
            hides: AtomicU64::new(0),
            hidden,
            #[cfg(test)]
            open,
            #[cfg(test)]
            kept,
        })))
    }

    fn hides(&self) -> u64 {
        self.0.hides.load(Ordering::Acquire)
    }

    /// Never waits.
    fn send(&self, mut line: Line) {
        line.lost = self.0.lost.swap(0, Ordering::AcqRel);
        let lost = line.lost;
        #[cfg(test)]
        self.0.open.fetch_add(1, Ordering::AcqRel);
        if self.0.news.try_send(News::Line(Box::new(line))).is_err() {
            self.0.lost.fetch_add(lost + 1, Ordering::AcqRel);
            #[cfg(test)]
            self.0.open.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Never waits. A key that finds no place is not looked after, and counts
    /// as a lost line.
    fn watch_key(&self, watch: Watch) {
        if self.0.news.try_send(News::Watch(watch)).is_err() {
            self.0.lost.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Never waits. A writer that has no place for it is not asleep.
    fn turn_begins(&self) {
        let turns = &self.0.turns;
        turns.open.store(true, Ordering::SeqCst);
        turns.began.store(true, Ordering::SeqCst);
        if turns.asleep.swap(false, Ordering::SeqCst) {
            let _ = self.0.news.try_send(News::Turns);
        }
    }

    /// Never waits. A line of the count that finds no place is lost.
    fn send_count(&self, line: String) {
        #[cfg(test)]
        self.0.open.fetch_add(1, Ordering::AcqRel);
        if self.0.news.try_send(News::Count(line)).is_err() {
            #[cfg(test)]
            self.0.open.fetch_sub(1, Ordering::AcqRel);
        }
    }

    #[cfg(test)]
    pub(crate) fn looks_for_test(&self) -> u64 {
        self.0.kept.load(Ordering::Acquire)
    }

    /// A line as each other one, without waiting until something is late.
    #[cfg(test)]
    pub(crate) fn line_for_test(&self) {
        let now = Instant::now();
        self.send(Line::new("turn", now, now));
    }

    /// Whether the writer has nothing left to do.
    #[cfg(test)]
    pub(crate) fn is_written_for_test(&self) -> bool {
        self.0.open.load(Ordering::Acquire) == 0
    }
}

impl Line {
    fn new(stage: &'static str, began: Instant, ended: Instant) -> Self {
        Self {
            stage,
            began,
            ended,
            at: SystemTime::now(),
            tab: None,
            cpu: None,
            times: Vec::new(),
            parts: Vec::new(),
            lost: 0,
            of: None,
            no_echo: false,
            was: None,
        }
    }

    fn json(&self) -> String {
        let ms = |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
        let mut line = Map::new();
        let mut put = |name: &str, value: Value| {
            line.insert(name.to_owned(), value);
        };
        put("at", time_text(self.at).into());
        put("stage", self.stage.into());
        put("ms", ms(self.ended - self.began).into());
        if let Some(cpu) = self.cpu {
            put("cpu", ms(cpu).into());
        }
        put("load", load().into());
        if let Some(tab) = self.tab {
            put("tab", tab.into());
        }
        if !self.parts.is_empty() {
            let parts = self.parts.iter();
            let parts = parts.map(|&(name, time)| (name.to_owned(), json!(ms(time))));
            put("parts", Value::Object(parts.collect()));
        }
        for &(name, time) in &self.times {
            put(name, ms(time).into());
        }
        if let Some(was) = self.was {
            put("was", was.into());
        }
        if self.no_echo {
            put("echo", false.into());
        }
        if self.lost > 0 {
            put("lost", self.lost.into());
        }
        Value::Object(line).to_string()
    }
}

/// The time of day here, as in RFC 3339.
fn time_text(at: SystemTime) -> String {
    let at = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let second = libc::time_t::try_from(at.as_secs()).unwrap_or_default();
    // SAFETY: an all-zero `tm` is valid, and both pointers are to locals.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&second, &mut tm);
        tm
    };
    let zone = tm.tm_gmtoff / 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{}{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        at.subsec_millis(),
        if zone < 0 { '-' } else { '+' },
        zone.abs() / 60,
        zone.abs() % 60,
    )
}

/// The load of the last minute, with one place.
fn load() -> f64 {
    let mut load = [0.];
    // SAFETY: the pointer is to one number, and one is asked for.
    let found = unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
    if found == 1 {
        (load[0] * 10.).round() / 10.
    } else {
        0.
    }
}

/// Has the disk for itself, on its own thread.
struct Writer {
    file: PathBuf,
    locked: fn() -> bool,
    turns: Arc<Turns>,
    /// The last moment in which the screen was found locked.
    unseen: Option<Instant>,
    /// Lines that the disk did not take.
    lost: u64,
    /// The log says once that the disk takes none.
    said: bool,
    /// Keys whose echo is not late yet, and those that were looked at.
    watched: Vec<Watch>,
    looks: Vec<Look>,
    #[cfg(test)]
    open: Arc<AtomicU64>,
    #[cfg(test)]
    kept: Arc<AtomicU64>,
}

impl Writer {
    /// Ends with the last [`Record`].
    fn run(mut self, waiting: &Receiver<News>) {
        // When the lock is asked for next while the window has turns.
        let mut looks_at = Instant::now() + LOOKS;
        loop {
            self.looks.retain(|look| look.times.strong_count() > 0);
            #[cfg(test)]
            self.kept.store(self.looks.len() as u64, Ordering::Release);
            let now = Instant::now();
            let awake = !self.turns.asleep.load(Ordering::SeqCst);
            let due = self.watched.iter().map(|watch| watch.due);
            let next = due.chain(awake.then_some(looks_at)).min();
            let news = match next {
                Some(next) => waiting.recv_timeout(next.saturating_duration_since(now)),
                None => waiting.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            self.look_after_keys();
            match news {
                Ok(News::Line(mut line)) => {
                    self.look();
                    self.ask(&mut line);
                    self.take(*line);
                    #[cfg(test)]
                    self.open.fetch_sub(1, Ordering::AcqRel);
                }
                Ok(News::Count(line)) => {
                    self.look();
                    // Not worth a word: the next one comes in a minute.
                    let file = self.file.with_file_name("turns.jsonl");
                    let _ = append(&file, &(line + "\n"), COUNT_MOST_BYTES);
                    #[cfg(test)]
                    self.open.fetch_sub(1, Ordering::AcqRel);
                }
                Ok(News::Watch(watch)) => {
                    self.watched.push(watch);
                    continue;
                }
                Ok(News::Turns) => self.look(),
                Err(RecvTimeoutError::Timeout) => {
                    // Woken for a key, or without turns to look at.
                    if Instant::now() < looks_at || self.turns.asleep.load(Ordering::SeqCst) {
                        continue;
                    }
                    self.look();
                    self.sleeps_without_turns();
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
            looks_at = Instant::now() + LOOKS;
        }
    }

    /// Looks at the program of each key whose echo is late by now.
    fn look_after_keys(&mut self) {
        let now = Instant::now();
        let (due, later) = std::mem::take(&mut self.watched)
            .into_iter()
            .partition::<Vec<_>, _>(|watch| watch.due <= now);
        self.watched = later;
        for watch in due {
            let times = watch.times.upgrade();
            if !times.is_some_and(|times| times.waits(watch.key)) {
                continue;
            }
            let Some(sample) = key_look::sample(watch.program) else {
                continue;
            };
            self.looks.retain(|look| look.tab != watch.tab);
            self.looks.push(Look {
                times: watch.times.clone(),
                tab: watch.tab,
                key: watch.key,
                program: watch.program,
                at: Instant::now(),
                sample,
            });
        }
    }

    /// Looks a second time for the line of a key that was looked at.
    fn ask(&mut self, line: &mut Line) {
        let same = |look: &Look| Some(look.tab) == line.tab && Some(look.key) == line.of;
        let Some(found) = self.looks.iter().position(same) else {
            return;
        };
        let look = self.looks.swap_remove(found);
        let looked = look.at.elapsed();
        let Some(after) = key_look::sample(look.program) else {
            return;
        };
        let Some(verdict) = key_look::verdict(&look.sample, &after, looked) else {
            return;
        };
        line.was = Some(verdict.was);
        line.times.extend([
            ("looked", looked),
            ("ran", verdict.ran),
            ("waited", verdict.waited),
        ]);
    }

    fn look(&mut self) {
        if (self.locked)() {
            self.unseen = Some(Instant::now());
        }
    }

    fn sleeps_without_turns(&self) {
        let turns = &self.turns;
        let any = || turns.began.swap(false, Ordering::SeqCst) || turns.open.load(Ordering::SeqCst);
        if !any() {
            turns.asleep.store(true, Ordering::SeqCst);
            // One that began in between may not have seen that.
            if any() {
                turns.asleep.store(false, Ordering::SeqCst);
            }
        }
    }

    fn take(&mut self, mut line: Line) {
        if self
            .unseen
            .is_some_and(|unseen| line.began <= unseen + AFTER_LOCK)
        {
            // Those before it are lost all the same.
            self.lost += line.lost;
            return;
        }
        line.lost += self.lost;
        self.lost = 0;
        if let Err(error) = append(&self.file, &(line.json() + "\n"), MOST_BYTES) {
            self.lost = line.lost + 1;
            if !std::mem::replace(&mut self.said, true) {
                eprintln!("{CLI}: slow moments are not recorded: {error}");
            }
        }
    }
}

/// Opens the file for each line: lines are rare, and the user may delete it.
fn append(path: &Path, line: &str, most: u64) -> io::Result<()> {
    let open = || -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.create(true).append(true).mode(0o600).open(path)
    };
    let mut file = open()?;
    let size = file.metadata()?.len();
    if size > 0 && size + line.len() as u64 > most {
        std::fs::rename(path, path.with_extension("1.jsonl"))?;
        file = open()?;
    }
    file.write_all(line.as_bytes())
}

fn clock(which: libc::clockid_t) -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: macOS knows the clocks that are asked for here, and the pointer
    // is to a local.
    unsafe { libc::clock_gettime(which, &mut now) };
    let second = u64::try_from(now.tv_sec).unwrap_or_default();
    Duration::new(second, u32::try_from(now.tv_nsec).unwrap_or_default())
}

/// How long this thread has run on a processor so far.
fn thread_ran() -> Duration {
    clock(libc::CLOCK_THREAD_CPUTIME_ID)
}

/// The turn of a thread that goes on now.
struct Turn {
    record: Record,
    /// When it began, and how long the thread had run until then.
    began: Option<(Instant, Duration)>,
    /// Nobody could see the window at the end of the turn before.
    was_hidden: bool,
    /// Counts the turns, so that a part knows whether it began in this one.
    number: u64,
    /// The open parts: when each began, and the time of the parts inside it.
    open: Vec<(Instant, Duration)>,
    done: Vec<(&'static str, Duration)>,
    count: Count,
}

impl Turn {
    /// Has the count so far written.
    fn write_count(&mut self, now: Instant, has_run: Duration) {
        let mut line = self.count.take(now, has_run);
        line.insert("at".to_owned(), time_text(SystemTime::now()).into());
        line.insert("load".to_owned(), load().into());
        self.record.send_count(Value::Object(line).to_string());
    }
}

thread_local! {
    static TURN: RefCell<Option<Turn>> = const { RefCell::new(None) };
}

fn in_turn<T>(act: impl FnOnce(&mut Turn) -> T) -> Option<T> {
    // Not there any more while the thread ends.
    let found = TURN.try_with(|turn| turn.try_borrow_mut().ok()?.as_mut().map(act));
    found.ok().flatten()
}

fn turn_begins() {
    in_turn(|turn| {
        turn.began = Some((Instant::now(), thread_ran()));
        turn.number += 1;
        turn.open.clear();
        turn.done.clear();
        turn.count.turn_begins();
        turn.record.turn_begins();
    });
}

pub(crate) fn turn_ends() {
    in_turn(|turn| {
        let shared = &turn.record.0;
        shared.turns.open.store(false, Ordering::SeqCst);
        let hidden = (shared.hidden)();
        if hidden {
            shared.hides.fetch_add(1, Ordering::AcqRel);
        }
        let Some((began, had_run)) = turn.began.take() else {
            return;
        };
        let now = Instant::now();
        let has_run = thread_ran();
        let ran = has_run.saturating_sub(had_run);
        turn.count.turn_ends(&turn.done, ran, hidden);
        if turn.count.is_due(now) {
            turn.write_count(now, has_run);
        }
        // The turn in which the window comes back began while it was hidden.
        let was_hidden = std::mem::replace(&mut turn.was_hidden, hidden);
        if now - began < LIMIT || hidden || was_hidden {
            return;
        }
        let mut line = Line::new("turn", began, now);
        line.cpu = Some(ran);
        let named: Duration = turn.done.iter().map(|(_, time)| *time).sum();
        turn.done.sort_by_key(|(_, time)| std::cmp::Reverse(*time));
        let parts = turn.done.iter().take(MOST_PARTS);
        line.parts = parts
            .filter(|(_, time)| *time >= Duration::from_millis(1))
            .copied()
            .collect();
        line.times = vec![("rest", (now - began).saturating_sub(named))];
        turn.record.send(line);
    });
}

/// Measures the turns of this thread from now on.
pub(crate) fn watch(record: &Record) {
    let turn = Turn {
        record: record.clone(),
        began: None,
        was_hidden: false,
        number: 0,
        open: Vec::new(),
        done: Vec::new(),
        count: Count::new(thread_ran()),
    };
    let first = TURN.with_borrow_mut(|now| now.replace(turn).is_none());
    if let Some(began) = OPENING.get() {
        in_turn(|turn| {
            turn.count = Count::since(began.0, began.1);
            turn.began = Some(began);
            turn.number += 1;
            turn.record.turn_begins();
        });
    }
    if first {
        macos::observe_this_thread();
    }
}

thread_local! {
    /// When the making of the window began, and how long the thread had run.
    static OPENING: Cell<Option<(Instant, Duration)>> = const { Cell::new(None) };
}

/// The window is being made, and with it the record: the first turn that
/// [`watch`] measures began here, and is named `open window`.
#[must_use]
pub(crate) struct Opening;

pub(crate) fn opening() -> Opening {
    OPENING.set(Some((Instant::now(), thread_ran())));
    Opening
}

impl Drop for Opening {
    fn drop(&mut self) {
        let Some((began, _)) = OPENING.take() else {
            return;
        };
        in_turn(|turn| {
            if turn.began.is_some_and(|(of_turn, _)| of_turn == began) {
                // Without the parts inside it.
                let inside: Duration = turn.done.iter().map(|(_, time)| *time).sum();
                let own = began.elapsed().saturating_sub(inside);
                turn.done.push(("open window", own));
            }
        });
    }
}

/// Something of `cause` reached the thread of the window. On a thread without
/// turns it is nothing.
pub(crate) fn came(cause: &str) {
    in_turn(|turn| turn.count.came(cause));
}

/// Writes the count of the turns now.
#[cfg(test)]
pub(crate) fn count_ends() {
    in_turn(|turn| turn.write_count(Instant::now(), thread_ran()));
}

/// How long one line of the count of this thread covers from now on. A
/// measurement does not wait as long as the app does.
#[doc(hidden)]
pub fn count_every(every: Duration) {
    in_turn(|turn| turn.count.every(every));
}

/// One turn of this thread, for a test without a run loop.
#[doc(hidden)]
pub fn turn<T>(act: impl FnOnce() -> T) -> T {
    turn_begins();
    let made = act();
    turn_ends();
    made
}

/// Names what the thread does until this is dropped. What an inner part takes
/// does not count for the outer one. On a thread without a turn it is nothing.
#[must_use]
pub(crate) struct Part {
    name: &'static str,
    /// The turn it began in, and its place among the open parts.
    place: Option<(u64, usize)>,
    /// It stays on its thread.
    _here: std::marker::PhantomData<*const ()>,
}

pub(crate) fn part(name: &'static str) -> Part {
    let place = in_turn(|turn| {
        turn.began?;
        turn.open.push((Instant::now(), Duration::ZERO));
        Some((turn.number, turn.open.len()))
    });
    Part {
        name,
        place: place.flatten(),
        _here: std::marker::PhantomData,
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let Some((number, place)) = self.place else {
            return;
        };
        in_turn(|turn| {
            // A dialog of macOS ran its own turns since then.
            if turn.number != number || turn.began.is_none() || turn.open.len() < place {
                return;
            }
            turn.open.truncate(place);
            let Some((began, inside)) = turn.open.pop() else {
                return;
            };
            let all = began.elapsed();
            if let Some((_, outer)) = turn.open.last_mut() {
                *outer += all;
            }
            let own = all.saturating_sub(inside);
            match turn.done.iter_mut().find(|(name, _)| *name == self.name) {
                Some((_, time)) => *time += own,
                None => turn.done.push((self.name, own)),
            }
        });
    }
}

/// Takes a lock, and names the wait for it when another thread holds it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let _waits = part("lock");
            mutex.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }
}

macro_rules! methods {
    ($($method:literal)*) => {
        &[$(($method, concat!("control ", $method))),*]
    };
}

/// The methods that the window answers. The text of a request is from outside.
const METHODS: &[(&str, &str)] = methods!(
    "app.restart" "ask.left" "ask.user" "config.auto_nudge" "msg.history" "msg.send" "profile.current"
    "profile.list" "profile.roles" "profile.select" "tab.auto_nudge" "tab.close" "tab.closed"
    "tab.focus" "tab.list" "tab.move" "tab.open" "tab.pin" "tab.read" "tab.reopen"
    "tab.send" "tab.sort" "tab.status" "tab.wait" "tty.run" "workspace.create"
    "workspace.discover" "workspace.list" "workspace.move" "workspace.pin"
    "workspace.select" "workspace.sort" "workspace.update"
);

/// The name of the part for a control command.
pub(crate) fn control_part(method: &str) -> &'static str {
    let known = METHODS.iter().find(|(known, _)| *known == method);
    known.map_or("control other", |(_, name)| name)
}

/// A key on its way.
struct Key {
    /// Which key of the tab it is.
    serial: u64,
    /// It is not a text, which a program echoes by its nature.
    no_echo: bool,
    pressed: Instant,
    /// The terminal got it.
    came: Instant,
    hides: u64,
    /// How many changes were put into the queue before it.
    before: u64,
    /// Which change it is.
    number: Option<u64>,
    /// What was before it is done.
    sent: Option<Instant>,
    /// `rustermd` has said that it is written.
    answered: Option<Instant>,
    /// The program has printed since everything before the key was done.
    printed: Option<Instant>,
    /// The first other screen: asked, read, and its number.
    screen: Option<(Instant, Instant, u64)>,
}

impl Key {
    /// The program has printed nothing for too long after the key.
    fn is_silent(&self, now: Instant) -> bool {
        let waits = self.printed.is_none() && self.screen.is_none();
        waits
            && self
                .answered
                .is_some_and(|at| now.saturating_duration_since(at) > NO_PICTURE)
    }
}

/// A change to the tab.
struct Change {
    at: Instant,
    hides: u64,
    /// The current screen was read. `None` while it is not.
    read: Option<(Instant, u64)>,
}

#[derive(Default)]
struct State {
    /// Changes that were put into the queue of the tab, and that are done.
    put: u64,
    done: u64,
    /// Keys that were measured so far.
    keys: u64,
    /// Screens that were read and are news for the window.
    screens: u64,
    /// The newest screen that a view was built with, and when it first was.
    built: Option<(u64, Instant)>,
    key: Option<Key>,
    change: Option<Change>,
}

/// When the key and the change of tab that are open in one tab came how far.
/// The window, the queue and the reader of the tab each say their part.
pub struct Times {
    /// For the thread that looks after a late key.
    this: Weak<Times>,
    tab: u64,
    /// Without it nothing is measured.
    record: Option<Record>,
    state: Mutex<State>,
}

impl Times {
    pub(crate) fn new(tab: u64, record: Option<Record>) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            tab,
            record,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Whether `rustermd` has written the key with this number and nothing
    /// has come of it yet.
    fn waits(&self, serial: u64) -> bool {
        self.state().key.as_ref().is_some_and(|key| {
            let nothing = key.printed.is_none() && key.screen.is_none();
            key.serial == serial && key.answered.is_some() && nothing
        })
    }

    /// [`Self::key_of`] a text in a tab whose program is not known.
    #[cfg(test)]
    pub(crate) fn key(&self) {
        self.key_of(true, || None);
    }

    /// The terminal got a key. Its bytes are the next thing that is typed.
    /// `echo` when it is a text. `program` is the one of the tab, which is
    /// looked at when the echo is late.
    pub(crate) fn key_of(&self, echo: bool, program: impl FnOnce() -> Option<u32>) {
        let Some(record) = &self.record else {
            return;
        };
        let now = Instant::now();
        let mut state = self.state();
        // One at a time, but a key that has no picture is not waited for.
        let open = state.key.as_ref();
        if open.is_some_and(|key| key.number.is_some() && !key.is_silent(now)) {
            return;
        }
        let before = state.put;
        state.keys += 1;
        let serial = state.keys;
        state.key = Some(Key {
            serial,
            no_echo: !echo,
            pressed: pressed(now, macos::since_key_press()),
            came: now,
            hides: record.hides(),
            before,
            number: None,
            sent: (state.done >= before).then_some(now),
            answered: None,
            printed: None,
            screen: None,
        });
        drop(state);
        if let Some(program) = program() {
            record.watch_key(Watch {
                times: self.this.clone(),
                tab: self.tab,
                key: serial,
                program,
                due: now + LIMIT,
            });
        }
    }

    /// The tab does not take the bytes of the key.
    pub(crate) fn refused(&self) {
        if self.record.is_some() {
            self.state().key.take_if(|key| key.number.is_none());
        }
    }

    /// A change goes into the queue. `types` when it writes for the user.
    pub(crate) fn put(&self, types: bool) {
        if self.record.is_none() {
            return;
        }
        let mut state = self.state();
        state.put += 1;
        let number = state.put;
        if let Some(key) = state.key.as_mut().filter(|key| key.number.is_none()) {
            if types {
                key.number = Some(number);
            }
        }
    }

    /// A change is done. `look` when it was dropped or not taken, or when it
    /// is one after which the screen is another one without any output.
    pub(crate) fn done(&self, look: bool) {
        let Some(record) = &self.record else {
            return;
        };
        let now = Instant::now();
        let mut state = self.state();
        state.done += 1;
        let done = state.done;
        let Some(key) = &mut state.key else {
            return;
        };
        if done >= key.before {
            key.sent.get_or_insert(now);
        }
        if key.answered.is_some() {
            // The next screen comes from this change and not from the key.
            if look && key.printed.is_none() && key.screen.is_none() {
                state.key = None;
            }
            return;
        }
        if key.number.is_none_or(|number| done < number) {
            return;
        }
        if look {
            state.key = None;
            return;
        }
        key.answered = Some(now);
        if now - key.pressed >= LIMIT && key.hides == record.hides() {
            let mut line = Line::new(
                concat!("key to ", crate::names::daemon!()),
                key.pressed,
                now,
            );
            line.tab = Some(self.tab);
            line.times = steps(
                key.pressed,
                &[
                    ("before", Some(key.came)),
                    ("queue", key.sent),
                    (crate::names::daemon!(), Some(now)),
                ],
            );
            record.send(line);
        }
        self.finish_key(record, &mut state);
    }

    /// `rustermd` says that the program printed.
    pub(crate) fn printed(&self) {
        if self.record.is_none() {
            return;
        }
        let mut state = self.state();
        let Some(key) = state.key.as_mut().filter(|key| key.sent.is_some()) else {
            return;
        };
        let now = Instant::now();
        if key.is_silent(now) {
            state.key = None;
        } else {
            key.printed.get_or_insert(now);
        }
    }

    /// A screen was read. `other` when it is not the one from before, and
    /// `current` when it is the first one since the tab is shown that is not
    /// out of date.
    pub(crate) fn screen(&self, asked: Instant, other: bool, current: bool) {
        if self.record.is_none() {
            return;
        }
        let now = Instant::now();
        let mut state = self.state();
        if !other {
            // What the program printed until then is no picture.
            if let Some(key) = state.key.as_mut().filter(|key| key.screen.is_none()) {
                key.printed.take_if(|at| *at <= asked);
            }
            if !current {
                return;
            }
        }
        state.screens += 1;
        let number = state.screens;
        if let Some(change) = state.change.as_mut().filter(|_| current) {
            change.read.get_or_insert((now, number));
        }
        if !other {
            return;
        }
        state.key.take_if(|key| key.is_silent(asked));
        if let Some(key) = &mut state.key {
            // The first one counts, also when the answer is heard later.
            if key.screen.is_none() && key.sent.is_some_and(|sent| asked >= sent) {
                key.screen = Some((asked, now, number));
            }
        }
    }

    /// The screens that were read so far. The window asks before it takes one.
    pub(crate) fn screens(&self) -> u64 {
        if self.record.is_none() {
            return 0;
        }
        self.state().screens
    }

    /// The tab is shown. `old` when its screen has to be read first.
    pub(crate) fn shown(&self, old: bool) {
        let Some(record) = &self.record else {
            return;
        };
        let now = Instant::now();
        let mut state = self.state();
        let screens = state.screens;
        state.change = Some(Change {
            at: now,
            hides: record.hides(),
            read: (!old).then_some((now, screens)),
        });
    }

    pub(crate) fn hidden(&self) {
        if self.record.is_some() {
            let mut state = self.state();
            (state.change, state.key) = (None, None);
        }
    }

    /// A view was built with the screen of this number, or a newer one.
    pub(crate) fn built(&self, number: u64) {
        let Some(record) = &self.record else {
            return;
        };
        let now = Instant::now();
        let mut state = self.state();
        if state.built.is_none_or(|(last, _)| last != number) {
            state.built = Some((number, now));
        }
        let shown = |change: &mut Change| change.read.is_some_and(|(_, needs)| number >= needs);
        if let Some(change) = state.change.take_if(shown) {
            if now - change.at >= LIMIT && change.hides == record.hides() {
                let mut line = Line::new("tab to picture", change.at, now);
                line.tab = Some(self.tab);
                let read = change.read.map(|(at, _)| at);
                line.times = steps(change.at, &[("reader", read), ("window", Some(now))]);
                record.send(line);
            }
        }
        self.finish_key(record, &mut state);
    }

    /// Ends the key when its answer and its picture are both there.
    fn finish_key(&self, record: &Record, state: &mut State) {
        let Some((built, at)) = state.built else {
            return;
        };
        let ready = |key: &mut Key| {
            key.answered.is_some() && key.screen.is_some_and(|(_, _, number)| built >= number)
        };
        let Some(key) = state.key.take_if(ready) else {
            return;
        };
        if at.saturating_duration_since(key.pressed) < LIMIT || key.hides != record.hides() {
            return;
        }
        let mut line = Line::new("key to picture", key.pressed, at);
        line.tab = Some(self.tab);
        line.of = Some(key.serial);
        line.no_echo = key.no_echo;
        // Without word of the program, the question for the screen was first.
        let asked = key.screen.map(|(asked, _, _)| asked);
        let printed = key.printed.or(asked);
        // What the key did was there before the answer was heard.
        let answered = key.answered.min(printed.or(key.answered));
        line.times = steps(
            key.pressed,
            &[
                ("before", Some(key.came)),
                ("queue", key.sent),
                (crate::names::daemon!(), answered),
                ("program", printed),
                ("reader", key.screen.map(|(_, read, _)| read)),
                ("window", Some(at)),
            ],
        );
        record.send(line);
    }
}

/// How long each step took. One that is known too late took no time, and none
/// is after the last.
fn steps(from: Instant, ends: &[(&'static str, Option<Instant>)]) -> Vec<(&'static str, Duration)> {
    let end = ends.last().and_then(|(_, at)| *at).unwrap_or(from);
    let mut last = from;
    ends.iter()
        .map(|&(name, at)| {
            let at = at.unwrap_or(last).min(end).max(last);
            (name, at - std::mem::replace(&mut last, at))
        })
        .collect()
}

/// What macOS says of the thread, the keys and the screen.
mod macos {
    use std::cell::Cell;
    use std::ffi::{c_char, c_void};
    use std::ptr::NonNull;
    use std::time::Duration;

    use block2::RcBlock;
    use objc2_app_kit::{
        NSApplication, NSApplicationOcclusionState, NSEvent, NSEventMask, NSEventModifierFlags,
        NSEventType,
    };
    use objc2_foundation::MainThreadMarker;

    use crate::turn_count::of_event;

    type Ref = *const c_void;

    const BEFORE_WAITING: usize = 1 << 5;
    const AFTER_WAITING: usize = 1 << 6;
    const UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: Ref;
        fn CFRunLoopGetCurrent() -> Ref;
        fn CFRunLoopAddObserver(run_loop: Ref, observer: Ref, mode: Ref);
        fn CFRunLoopObserverCreate(
            allocator: Ref,
            activities: usize,
            repeats: u8,
            order: isize,
            call: extern "C" fn(Ref, usize, *mut c_void),
            context: Ref,
        ) -> Ref;
        fn CFRelease(what: Ref);
        fn CFStringCreateWithCString(allocator: Ref, text: *const c_char, encoding: u32) -> Ref;
        fn CFDictionaryGetValue(dictionary: Ref, key: Ref) -> Ref;
        fn CFBooleanGetValue(value: Ref) -> u8;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGSessionCopyCurrentDictionary() -> Ref;
        fn CGMainDisplayID() -> u32;
        fn CGDisplayIsAsleep(display: u32) -> u32;
    }

    extern "C" fn begins(_: Ref, _: usize, _: *mut c_void) {
        super::turn_begins();
    }

    extern "C" fn ends(_: Ref, _: usize, _: *mut c_void) {
        super::turn_ends();
    }

    /// Has the run loop of this thread tell of its turns. winit draws in an
    /// observer with the last place too, which it made earlier, so that one
    /// runs first. The end of a run (`kCFRunLoopExit`) is no end of a turn:
    /// AppKit handles the event after it.
    pub(super) fn observe_this_thread() {
        watch_events();
        // SAFETY: the calls follow the rules of CoreFoundation. The run loop
        // keeps the observers, and both functions stay for the whole program.
        unsafe {
            let none = std::ptr::null();
            for (when, order, call) in [
                (AFTER_WAITING, isize::MIN, begins as extern "C" fn(_, _, _)),
                (BEFORE_WAITING, isize::MAX, ends),
            ] {
                let observer = CFRunLoopObserverCreate(none, when, 1, order, call, none);
                if !observer.is_null() {
                    CFRunLoopAddObserver(CFRunLoopGetCurrent(), observer, kCFRunLoopCommonModes);
                    CFRelease(observer);
                }
            }
        }
    }

    /// Tells the count of the turns of each event that the window gets. Surface
    /// does not tell why the thread woke. Not off the main thread, as in a test.
    fn watch_events() {
        if MainThreadMarker::new().is_none() {
            return;
        }
        let heard = RcBlock::new(|event: NonNull<NSEvent>| {
            // SAFETY: AppKit hands the block a live event.
            let found = unsafe { event.as_ref() };
            let kind = found.r#type();
            // Only a key has a key code.
            let code = match kind {
                NSEventType::KeyDown => found.keyCode(),
                _ => 0,
            };
            let command = found
                .modifierFlags()
                .contains(NSEventModifierFlags::Command);
            super::came(of_event(kind, command, code));
            event.as_ptr()
        });
        // SAFETY: the block gives back the event that it was given.
        let monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::Any, &heard)
        };
        // It stays for the whole program.
        std::mem::forget(monitor);
    }

    /// Whether no part of the window can be seen. Not known off the main
    /// thread, as in a test.
    pub(super) fn is_hidden() -> bool {
        MainThreadMarker::new().is_some_and(|here| {
            let state = NSApplication::sharedApplication(here).occlusionState();
            !state.contains(NSApplicationOcclusionState::Visible)
        })
    }

    /// Whether the screen is locked or dark. Asks another program, so not on
    /// the thread of the window.
    pub(super) fn is_locked() -> bool {
        // SAFETY: what the first two calls make is released once. The value
        // belongs to the dictionary and is a CFBoolean.
        unsafe {
            if CGDisplayIsAsleep(CGMainDisplayID()) != 0 {
                return true;
            }
            let session = CGSessionCopyCurrentDictionary();
            if session.is_null() {
                return false;
            }
            let name = c"CGSSessionScreenIsLocked".as_ptr();
            let key = CFStringCreateWithCString(std::ptr::null(), name, UTF8);
            let mut locked = false;
            if !key.is_null() {
                let value = CFDictionaryGetValue(session, key);
                locked = !value.is_null() && CFBooleanGetValue(value) != 0;
                CFRelease(key);
            }
            CFRelease(session);
            locked
        }
    }

    thread_local! {
        /// The time stamp of the last key press that was asked for.
        static LAST: Cell<f64> = const { Cell::new(0.) };
    }

    /// How long ago the key was pressed that AppKit hands out now. Zero for a
    /// text without a key press of its own, such as a second one of a press.
    pub(super) fn since_key_press() -> Duration {
        let Some(here) = MainThreadMarker::new() else {
            return Duration::ZERO;
        };
        let event = NSApplication::sharedApplication(here).currentEvent();
        let Some(event) = event.filter(|event| event.r#type() == NSEventType::KeyDown) else {
            return Duration::ZERO;
        };
        let at = event.timestamp();
        if LAST.replace(at) == at {
            return Duration::ZERO;
        }
        // The clock of the time stamp: seconds since the start, without sleep.
        let now = super::clock(libc::CLOCK_UPTIME_RAW).as_secs_f64();
        Duration::try_from_secs_f64(now - at).unwrap_or_default()
    }
}
