//! Finds the Claude Code session of every daemon-backed tab, with one process
//! walk and one daemon query for all of them in each pass.
//!
//! A tab that `rustermd` runs has no terminal of its own in the window, so the
//! window looks for the session from the shell's pid, on a background thread.
//! A wake of a tab asks for a pass. That is not enough: a tab that is not shown
//! wakes the window once and then no more, so a Claude that starts, or gets
//! another session, after that would never be seen. So a pass is also made
//! every [`PERIOD`], which walks only when something changed: a session file,
//! the list of tabs, what the end of a transcript says, or a process that had
//! a session file at the last walk and has ended or gave its id to another. A
//! transcript that only grew is no change: an agent at work would make every
//! wake walk. `claude attach` writes no file, neither when it starts nor when
//! it ends. So a wake walks too when nothing changed and the last walk is
//! [`PERIOD`] old, and so does the timer while a transcript grows. A wake that
//! is skipped for that is tried once more when the walk is that old.
//!
//! A pass only changes a tab's value when the walk says something new. A value
//! that cannot be read is kept, and so is every value while the daemon cannot
//! be asked: a stopped or lost daemon ends the shells, and that is not Claude
//! ending. A tab whose shell has ended gets no conversation: its pid can belong
//! to another process.

use crate::names::DAEMON;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::agy_scan;
use crate::claude_session::{
    self, Children, ClaudeSessionInfo, Detection, Files, Folder, Starts, Transcripts,
};
use crate::daemon::{DaemonStatus, SessionInfo};
use crate::daemon_client::DaemonClient;
use crate::live::SessionId;
use crate::wake;

/// The interval of the passes: about one a second, at most. A burst of
/// wakes is one pass, and a wake that comes during the interval is served by
/// one more pass after it.
pub(crate) const SCAN_INTERVAL: Duration = Duration::from_secs(1);
/// The time between the passes that no wake asks for.
const PERIOD: Duration = Duration::from_secs(5);

/// The shell of a daemon session.
#[derive(Clone, Copy)]
pub(crate) struct Shell {
    pub(crate) pid: u32,
    /// The daemon still lists it, and another process can have its pid now.
    pub(crate) ended: bool,
}

/// The shell of each daemon session, or `None` when the daemon cannot be
/// asked. One call serves a whole pass.
pub(crate) type Shells = Arc<dyn Fn() -> Option<HashMap<SessionId, Shell>> + Send + Sync>;

/// The shells that `status` lists.
pub(crate) fn shells_of(status: &DaemonStatus) -> HashMap<SessionId, Shell> {
    let shell = |info: &SessionInfo| {
        let ended = info.exit.is_some();
        info.pid.map(|pid| (info.id, Shell { pid, ended }))
    };
    status.sessions.iter().filter_map(shell).collect()
}

/// The process table: `(pid, ppid)` pairs.
pub(crate) type Table = Arc<dyn Fn() -> Vec<(u32, u32)> + Send + Sync>;
/// The value a tab shows: shared with its `Live`, which keeps it alive.
pub(crate) type Slot = Arc<Mutex<Option<ClaudeSessionInfo>>>;

struct Target {
    session: SessionId,
    slot: Slot,
    /// The session files of the tab's profile. `None` is the default folder.
    dir: Option<PathBuf>,
    /// A pass could say what runs under this shell.
    known: Arc<AtomicBool>,
}

/// A tab of one pass: its session, value, folder of session files, and mark.
type Looked = (SessionId, Slot, Option<PathBuf>, Arc<AtomicBool>);

/// What a pass says of one tab.
enum Says {
    /// The tab has this conversation, or none.
    Has(Option<ClaudeSessionInfo>),
    /// It cannot be told now for a non-ancestry reason (missing transcript,
    /// unsure move, unreadable file, raced process) and must be tried again on
    /// every pass.
    NotNow,
    /// Transient unknown ancestry: allowed one early retry before remembering
    /// the unchanged failure.
    NotNowAncestry,
    /// It cannot be told until a process, file, or output changes.
    Nothing,
}

impl From<Detection> for Says {
    fn from(detection: Detection) -> Self {
        match detection {
            Detection::Found(info) => Self::Has(Some(info)),
            Detection::Gone => Self::Has(None),
            Detection::Unknown | Detection::Unsure(_) => Self::NotNow,
            Detection::Helpers(_) => Self::Nothing,
        }
    }
}

impl Says {
    /// Of a tab whose shell had `pid` and has ended. No process is asked: the
    /// one that has the pid now is not of this tab. A Claude that ran in place
    /// of the shell and was killed leaves its file, and the tab what it has.
    fn of_ended(pid: u32, folder: &Folder) -> Self {
        if folder.is_unreadable() {
            Self::NotNow
        } else if folder.has_terminal(pid) {
            Self::Nothing
        } else {
            Self::Has(None)
        }
    }
}

/// What a pass depends on: the tabs, and the session files of their folders.
#[derive(PartialEq)]
struct Stamp {
    tabs: Vec<SessionId>,
    files: Vec<(PathBuf, u64, Option<SystemTime>)>,
}

/// The tabs that are looked at for an `agy` (#412).
struct AgyTabs {
    data: Option<PathBuf>,
    tabs: Vec<(SessionId, agy_scan::Slot)>,
    /// The shell of each, as the daemon told it once: it does not change. It
    /// goes with its tab, and all of them with a daemon that cannot be asked.
    /// `None` for one that had ended. A pid whose shell has ended since answers
    /// nothing.
    shells: HashMap<SessionId, Option<u32>>,
}

#[derive(PartialEq)]
struct UnknownKey {
    stamp: Stamp,
    claudes: Vec<(u32, Option<i64>)>,
    not_now: Vec<SessionId>,
}

/// What is kept from one pass to the next.
#[derive(Default)]
struct State {
    /// The stamp of the last pass, if it could answer for every tab.
    complete: Option<Stamp>,
    /// Transient `Says::NotNow` results from the last pass, allowed one early
    /// retry before the unchanged failure is remembered as complete.
    retried_unknown: Option<UnknownKey>,
    walked: Option<Instant>,
    files: Files,
    transcripts: Transcripts,
    /// Each process that had a session file at the last pass, with its start,
    /// or `None` when it did not run.
    claudes: Vec<(u32, Option<i64>)>,
}

/// What one pass said.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Pass {
    /// The tabs whose value changed.
    pub(crate) changed: Vec<SessionId>,
    /// The tabs of which it could not say what runs in them.
    pub(crate) unsure: Vec<SessionId>,
}

/// What [`Scanner::scan_within`] ends with.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScanOutcome {
    Done(Pass),
    /// Nothing was changed, and a tab may have an id that is not saved.
    TimedOut,
    /// The daemon or the processes could not be asked: the same holds.
    Unavailable,
}

#[cfg(test)]
type Names = Arc<dyn Fn(u32) -> Option<Vec<u8>> + Send + Sync>;
#[cfg(test)]
type Args = Arc<dyn Fn(u32) -> Vec<String> + Send + Sync>;

/// The tabs to look at, and the walk that serves them.
pub(crate) struct Scanner {
    targets: Mutex<Vec<Target>>,
    dir: Mutex<Option<PathBuf>>,
    agy: Mutex<AgyTabs>,
    shells: Shells,
    table: Table,
    /// When the process with an id started.
    starts: Starts,
    #[cfg(test)]
    names: Mutex<Names>,
    #[cfg(test)]
    args: Mutex<Args>,
    walks: AtomicUsize,
    #[cfg(test)]
    pass_threads: Mutex<Vec<std::thread::ThreadId>>,
    unreachable: AtomicBool,
    /// Held over a pass, so that an older one cannot win.
    state: Mutex<State>,
    /// How old a walk must be for a wake to walk with nothing changed.
    rewalk: Duration,
}

impl Scanner {
    pub(crate) fn new(shells: Shells, table: Table) -> Self {
        Self {
            targets: Mutex::default(),
            dir: Mutex::new(claude_session::default_sessions_dir()),
            agy: Mutex::new(AgyTabs {
                data: agy_scan::default_data_dir(),
                tabs: Vec::new(),
                shells: HashMap::new(),
            }),
            shells,
            table,
            starts: claude_session::starts(),
            #[cfg(test)]
            names: Mutex::new(Arc::new(claude_session::process_name)),
            #[cfg(test)]
            args: Mutex::new(Arc::new(claude_session::process_args)),
            walks: AtomicUsize::new(0),
            #[cfg(test)]
            pass_threads: Mutex::default(),
            unreachable: AtomicBool::new(false),
            state: Mutex::default(),
            rewalk: PERIOD,
        }
    }

    /// Reads the session files of this folder instead of the default one.
    #[cfg(test)]
    pub(crate) fn set_dir(&self, dir: PathBuf) {
        *self.dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    #[cfg(test)]
    pub(crate) fn set_names(&self, names: Names) {
        *self.names.lock().unwrap_or_else(PoisonError::into_inner) = names;
    }

    #[cfg(test)]
    pub(crate) fn set_args(&self, args: Args) {
        *self.args.lock().unwrap_or_else(PoisonError::into_inner) = args;
    }

    /// Adds a tab of the default profile. The scanner forgets it once its slot
    /// has no other holder.
    #[cfg(test)]
    pub(crate) fn register(&self, session: SessionId, slot: Slot) {
        self.register_in(session, slot, None);
    }

    /// Adds a tab whose session files are in `dir`.
    pub(crate) fn register_in(&self, session: SessionId, slot: Slot, dir: Option<PathBuf>) {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Target {
                session,
                slot,
                dir,
                known: Arc::default(),
            });
    }

    fn agy(&self) -> MutexGuard<'_, AgyTabs> {
        self.agy.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Looks for an `agy` in this tab too, until the slot has no other holder.
    pub(crate) fn watch_agy(&self, session: SessionId, slot: agy_scan::Slot) {
        self.agy().tabs.push((session, slot));
    }

    /// Reads the data of `agy` in this folder instead of the default one.
    #[cfg(test)]
    pub(crate) fn set_agy_dir(&self, dir: PathBuf) {
        self.agy().data = Some(dir);
    }

    /// Looks at the terminal of each tab for its `agy`. Returns the tabs of
    /// which something else is known now. It is apart from the pass for Claude
    /// Code, which walks only when a file of Claude Code changed.
    fn agy_pass(&self) -> Vec<SessionId> {
        let new = {
            let mut agy = self.agy();
            // Only the scanner holds the slot of a tab whose window view is gone.
            agy.tabs.retain(|(_, slot)| Arc::strong_count(slot) > 1);
            let AgyTabs { tabs, shells, .. } = &mut *agy;
            shells.retain(|id, _| tabs.iter().any(|(tab, _)| tab == id));
            // A new daemon gives the ids again.
            if self.unreachable() {
                shells.clear();
            }
            agy.tabs.iter().any(|(id, _)| !agy.shells.contains_key(id))
        };
        // Asked with nothing held: the window registers a tab meanwhile.
        let told = (new && !self.unreachable())
            .then(|| (self.shells)())
            .flatten();
        let (data, tabs) = {
            let mut agy = self.agy();
            let AgyTabs { tabs, shells, .. } = &mut *agy;
            for (id, shell) in told.into_iter().flatten() {
                if tabs.iter().any(|(tab, _)| *tab == id) {
                    shells.insert(id, (!shell.ended).then_some(shell.pid));
                }
            }
            let shell = |(id, slot): &(SessionId, agy_scan::Slot)| {
                Some((*id, (*agy.shells.get(id)?)?, Arc::clone(slot)))
            };
            let tabs: Vec<_> = agy.tabs.iter().filter_map(shell).collect();
            (agy.data.clone(), tabs)
        };
        let Some(data) = data else {
            return Vec::new();
        };
        // The system names open files by their real path.
        let data = std::fs::canonicalize(&data).unwrap_or(data);
        let mut changed = Vec::new();
        for (session, pid, slot) in tabs {
            let lock = || slot.lock().unwrap_or_else(PoisonError::into_inner);
            // Not held while the system is asked: the window reads it.
            let mut seen = lock().clone();
            let differs = seen.see(pid, &agy_scan::Mac, &data);
            if lock().keep(seen) && differs {
                changed.push(session);
            }
        }
        changed
    }

    /// The tabs that still have a view.
    fn tabs(&self) -> Vec<Looked> {
        let default = self
            .dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut targets = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        // Only the scanner holds the slot of a tab whose window view is gone.
        targets.retain(|t| Arc::strong_count(&t.slot) > 1);
        targets
            .iter()
            .map(|t| {
                let dir = t.dir.clone().or_else(|| default.clone());
                (t.session, Arc::clone(&t.slot), dir, Arc::clone(&t.known))
            })
            .collect()
    }

    fn stamp(tabs: &[Looked]) -> Stamp {
        let mut dirs: Vec<&PathBuf> = tabs.iter().filter_map(|t| t.2.as_ref()).collect();
        dirs.sort();
        dirs.dedup();
        let mut files = Vec::new();
        for dir in dirs {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "json") {
                    let found = entry.metadata().ok();
                    let len = found.as_ref().map_or(0, std::fs::Metadata::len);
                    files.push((path, len, found.and_then(|m| m.modified().ok())));
                }
            }
        }
        files.sort();
        Stamp {
            tabs: tabs.iter().map(|t| t.0).collect(),
            files,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether everything a pass reads is as at the last complete one.
    fn unchanged(&self, state: &mut State) -> bool {
        !self.unreachable()
            && state.complete.as_ref() == Some(&Self::stamp(&self.tabs()))
            && state
                .claudes
                .iter()
                .all(|&(pid, start)| (self.starts)(pid) == start)
            && state.transcripts.unchanged()
    }

    /// A pass that the timer asks for, with no event behind it. It does nothing
    /// while the tabs and the files are as at the last complete pass, unless an
    /// agent is at work and the last walk is [`PERIOD`] old: what writes no
    /// file, as the start or the end of a `claude attach`, is found by a walk
    /// only, and no wake may follow it.
    pub(crate) fn periodic(&self) -> Vec<SessionId> {
        let mut state = self.state();
        let old = state.walked.is_none_or(|at| at.elapsed() >= self.rewalk);
        // Asked first: it finds out whether a transcript grew.
        if self.unchanged(&mut state) && !(old && state.transcripts.grew()) {
            return Vec::new();
        }
        self.pass(state, None)
            .map_or_else(Vec::new, |pass| pass.changed)
    }

    /// A pass that a wake asks for: as [`Self::periodic`], but it also walks
    /// when the last walk is [`PERIOD`] old. Returns the tabs that changed.
    #[cfg(test)]
    pub(crate) fn scan(&self) -> Vec<SessionId> {
        self.wake_scan().0
    }

    /// As [`Self::scan`]. A pass that is not made because the last walk is too
    /// new also gives the time to try again.
    fn wake_scan(&self) -> (Vec<SessionId>, Option<Instant>) {
        let mut state = self.state();
        let due = state.walked.map(|at| at + self.rewalk);
        if due.is_some_and(|due| Instant::now() < due) && self.unchanged(&mut state) {
            return (Vec::new(), due);
        }
        let pass = self.pass(state, None);
        (pass.map_or_else(Vec::new, |pass| pass.changed), None)
    }

    /// Makes a pass on a thread of its own and returns at once. `done` is
    /// called once, on another thread, when the pass is done or after `max`.
    /// A pass that is late changes nothing: a later one does its work.
    pub(crate) fn scan_within(
        self: &Arc<Self>,
        max: Duration,
        done: impl FnOnce(ScanOutcome) + Send + 'static,
    ) {
        let scanner = Arc::clone(self);
        std::thread::spawn(move || {
            let deadline = Instant::now() + max;
            let (tell, told) = mpsc::channel();
            std::thread::spawn(move || {
                let state = scanner.state();
                let _ = tell.send(scanner.pass(state, Some(deadline)));
            });
            done(match told.recv_timeout(max) {
                Ok(Some(pass)) => ScanOutcome::Done(pass),
                Err(RecvTimeoutError::Timeout) => ScanOutcome::TimedOut,
                Ok(None) if Instant::now() >= deadline => ScanOutcome::TimedOut,
                Ok(None) | Err(RecvTimeoutError::Disconnected) => ScanOutcome::Unavailable,
            });
        });
    }

    /// `None` when the daemon or the processes could not be asked, or when
    /// `deadline` passed before the values were to be changed.
    fn pass(&self, mut state: MutexGuard<'_, State>, deadline: Option<Instant>) -> Option<Pass> {
        #[cfg(test)]
        self.pass_threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(std::thread::current().id());
        let prev_retried = state.retried_unknown.take();
        state.complete = None;
        state.walked = Some(Instant::now());
        state.transcripts.start_pass();
        state.claudes.clear();
        let tabs = self.tabs();
        if tabs.is_empty() {
            return Some(Pass::default());
        }
        // Taken first: a file written during the pass makes the next one walk.
        let stamp = Self::stamp(&tabs);
        // Asked first, also without files: a daemon that cannot be asked ends
        // its shells, and then nothing is known.
        let Some(shells) = (self.shells)() else {
            self.unreachable.store(true, Ordering::SeqCst);
            return None;
        };
        self.unreachable.store(false, Ordering::SeqCst);
        let mut folders: BTreeMap<PathBuf, Vec<(SessionId, Slot, Arc<AtomicBool>)>> =
            BTreeMap::new();
        for (session, slot, dir, known) in tabs {
            if let Some(dir) = dir {
                folders.entry(dir).or_default().push((session, slot, known));
            }
        }
        // One process table for the whole pass, read only if a folder needs it.
        let mut children = None;
        let without = Children::default();
        let mut found_all = Vec::new();
        let mut not_now = Vec::new();
        let mut retry_always = false;
        for (dir, tabs) in folders {
            let folder = Folder::load_with(&dir, &mut state.files);
            // Before the table is read: one that ends after it must differ.
            let claudes = folder.pids().map(|pid| (pid, (self.starts)(pid)));
            state.claudes.extend(claudes);
            let mut running = Vec::new();
            let mut pids = Vec::new();
            for tab in tabs {
                match shells.get(&tab.0) {
                    Some(shell) if shell.ended => {
                        found_all.push((tab, Says::of_ended(shell.pid, &folder)));
                    }
                    shell => {
                        pids.push(shell.map_or(0, |shell| shell.pid));
                        running.push(tab);
                    }
                }
            }
            if running.is_empty() {
                continue;
            }
            // The table is read after the session files: the process of every
            // file that was read is in it, unless it has ended.
            let children = if folder.is_empty() {
                &without
            } else {
                children.get_or_insert_with(|| {
                    self.walks.fetch_add(1, Ordering::SeqCst);
                    Children::of(&(self.table)())
                })
            };
            // Without a process table no tab is changed, as the window would not
            // be told of it. The next pass tries again.
            #[cfg(test)]
            let found = {
                let names = Arc::clone(&self.names.lock().unwrap_or_else(PoisonError::into_inner));
                let args = Arc::clone(&self.args.lock().unwrap_or_else(PoisonError::into_inner));
                claude_session::detect_trees_for_scan_with_names(
                    &pids,
                    &folder,
                    children,
                    |pid| args(pid),
                    |pid| names(pid),
                    &mut state.transcripts,
                )?
            };
            #[cfg(not(test))]
            let found = claude_session::detect_trees_for_scan(
                &pids,
                &folder,
                children,
                claude_session::process_args,
                &mut state.transcripts,
            )?;
            found_all.extend(
                running
                    .into_iter()
                    .zip(found.into_iter().map(|(det, unknown)| match unknown {
                        claude_session::ScanUnknown::StableAncestry => Says::Nothing,
                        claude_session::ScanUnknown::TransientAncestry => Says::NotNowAncestry,
                        claude_session::ScanUnknown::None => Says::from(det),
                    })),
            );
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return None;
        }
        let mut pass = Pass::default();
        for ((session, slot, known), says) in found_all {
            let next = match says {
                Says::Has(next) => next,
                Says::NotNow => {
                    retry_always = true;
                    pass.unsure.push(session);
                    continue;
                }
                Says::NotNowAncestry => {
                    not_now.push(session);
                    pass.unsure.push(session);
                    continue;
                }
                Says::Nothing => {
                    pass.unsure.push(session);
                    continue;
                }
            };
            let mut value = slot.lock().unwrap_or_else(PoisonError::into_inner);
            let differs = *value != next;
            if differs {
                *value = next;
            }
            // After the value: who reads "known" reads what it is known as.
            let first = !known.swap(true, Ordering::SeqCst);
            // A tab first known to have none is told too: it may hold the id of
            // a Claude that ended.
            if differs || first && value.is_none() {
                pass.changed.push(session);
            }
        }
        if retry_always {
            state.complete = None;
            state.retried_unknown = None;
        } else if not_now.is_empty() {
            state.complete = Some(stamp);
        } else {
            let mut claudes = state.claudes.clone();
            claudes.sort_unstable();
            not_now.sort_unstable();
            let key = UnknownKey {
                stamp,
                claudes,
                not_now,
            };
            if prev_retried.as_ref() == Some(&key) {
                state.complete = Some(key.stamp);
            } else {
                state.retried_unknown = Some(key);
            }
        }
        Some(pass)
    }

    /// Whether nothing is known yet of the Claude of this tab.
    pub(crate) fn unknown(&self, session: SessionId) -> bool {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|t| t.session == session && !t.known.load(Ordering::SeqCst))
    }

    /// Whether the last pass could not ask the daemon.
    pub(crate) fn unreachable(&self) -> bool {
        self.unreachable.load(Ordering::SeqCst)
    }

    /// Process walks made so far.
    #[cfg(test)]
    pub(crate) fn walks(&self) -> usize {
        self.walks.load(Ordering::SeqCst)
    }

    /// Whether this thread ever made a pass itself.
    #[cfg(test)]
    pub(crate) fn scanned_here(&self) -> bool {
        self.pass_threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&std::thread::current().id())
    }

    /// Tabs registered and not yet forgotten.
    #[cfg(test)]
    pub(crate) fn tab_count(&self) -> usize {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// Writes into the workspaces `file` the Claude ids that it does not have yet
/// for the tabs that the daemon at `socket` runs, within `max`. Nothing else of
/// the file changes, and no id is taken away. For a window that has no state of
/// these tabs, such as the one that offers to update `rustermd`.
///
/// `Ok` names the Claude tabs that still have no id: empty means that all are
/// saved. `Err` says why nothing could be checked, which is not the same.
pub(crate) fn save_claude_ids(
    socket: &Path,
    file: &Path,
    max: Duration,
) -> Result<Vec<String>, String> {
    let (socket, file) = (socket.to_owned(), file.to_owned());
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        let run = || {
            let status = DaemonClient::connect_any_version(&socket)
                .and_then(|client| client.status())
                .map_err(|e| format!("cannot ask {DAEMON}: {e}"))?;
            let default = claude_session::default_sessions_dir().ok_or("HOME is not set")?;
            let table: Table = Arc::new(claude_session::list_pid_ppid);
            save_ids(&status, &file, &default, table)
        };
        let _ = done.send(run());
    });
    result
        .recv_timeout(max)
        .map_err(|_| "the Claude sessions were not checked in time".to_owned())?
}

/// Where a tab is in the file: desk, workspace and tab.
pub(crate) type Place = (usize, usize, usize);

/// The saved tab of each daemon session, by its tab id or its place in the
/// layout. Never by a folder alone, which a shell can change: a wrong tab would
/// resume another conversation.
fn places(status: &DaemonStatus, desks: &[&Value]) -> HashMap<SessionId, Place> {
    let mut found: HashMap<SessionId, Place> = HashMap::new();
    let mut taken = HashSet::new();
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let folder_of = |info: &SessionInfo| Value::from(info.folder.to_string_lossy().into_owned());
    for (d, desk) in desks.iter().enumerate() {
        let profile = desk["profile"]["id"]
            .as_str()
            .unwrap_or(crate::profiles::DEFAULT);
        let own: Vec<&SessionInfo> = status
            .sessions
            .iter()
            .filter(|s| s.binding.profile_id == profile)
            .collect();
        for (w, workspace) in list(&desk["workspaces"]).iter().enumerate() {
            let tabs = list(&workspace["tabs"]);
            let name = workspace["name"].as_str();
            let mut take = |session: SessionId, t: usize| {
                if !found.contains_key(&session) && taken.insert((d, w, t)) {
                    found.insert(session, (d, w, t));
                }
            };
            // By the tab id.
            for (t, tab) in tabs.iter().enumerate() {
                let id = tab["tab_id"].as_str();
                if let Some(s) = own
                    .iter()
                    .find(|s| id.is_some() && s.tab_id.as_deref() == id)
                {
                    take(s.id, t);
                }
            }
            // By the place in the layout, for a daemon that keeps no tab ids.
            let laid = status
                .layout
                .iter()
                .filter(|_| d == 0)
                .flat_map(|layout| &layout.workspaces)
                .filter(|laid| Some(laid.name.as_str()) == name && laid.tabs.len() == tabs.len());
            for laid in laid {
                for (t, slot) in laid.tabs.iter().enumerate() {
                    let session = own.iter().find(|s| slot.live == Some(s.id));
                    if let Some(s) =
                        session.filter(|s| s.tab_id.is_none() && folder_of(s) == tabs[t]["folder"])
                    {
                        take(s.id, t);
                    }
                }
            }
        }
    }
    found
}

/// The saved tabs whose `agy` conversation will not come back, for a window
/// that has no tabs of its own. `look` looks at the terminal of a shell.
pub(crate) fn agy_lost_saved(
    status: &DaemonStatus,
    saved: &Value,
    look: &dyn Fn(u32) -> agy_scan::Seen,
) -> Vec<String> {
    let inactive = saved["inactive"].as_array().into_iter().flatten();
    let desks: Vec<&Value> = std::iter::once(saved).chain(inactive).collect();
    let at = places(status, &desks);
    let mut lost = Vec::new();
    for session in status.sessions.iter().filter(|s| s.exit.is_none()) {
        let (Some(&(d, w, t)), Some(pid)) = (at.get(&session.id), session.pid) else {
            continue;
        };
        let tab = &desks[d]["workspaces"][w]["tabs"][t];
        let seen = look(pid);
        let app = session.status.as_ref().and_then(|s| s.app.as_deref());
        let in_front = !matches!(seen.look, agy_scan::Look::Unknown | agy_scan::Look::Gone);
        let app = crate::Program::from_app(app);
        // One that is stopped or in the background leaves its tab a shell.
        let behind = seen.agy_there() && app == crate::Program::Shell;
        let is_agy = in_front || behind || app == crate::Program::Agy;
        if !is_agy || seen.nothing_sent() {
            continue;
        }
        let kept = &tab["other_agent"];
        let comes_back = kept["kind"] == crate::other_agent::AGY
            && kept["session_id"]
                .as_str()
                .is_some_and(crate::other_agent::is_agy_id)
            // One that waits is not the conversation of what runs now.
            && (kept["waits"] != true || kept["asked"] == true);
        if !comes_back {
            lost.push(saved_name(tab));
        }
    }
    lost
}

fn saved_name(tab: &Value) -> String {
    let folder = || Path::new(tab["folder"].as_str()?).file_name()?.to_str();
    tab["session_name"]
        .as_str()
        .or_else(folder)
        .unwrap_or_default()
        .to_owned()
}

/// The fields of a saved tab that hold a conversation.
const ID_FIELDS: [&str; 2] = ["claude_session_id", "waiting_claude_session_id"];
/// The list of those that wait behind (#289).
const FURTHER: &str = "further_waiting_session_ids";
/// Set while the own conversation of a tab with two was not resumed.
const OWN_WAITS: &str = "own_waits";

/// Every conversation of a saved tab.
fn ids_of(tab: &Value) -> impl Iterator<Item = &str> {
    let fields = ID_FIELDS.iter().filter_map(|key| tab[key].as_str());
    let further = tab[FURTHER].as_array().into_iter().flatten();
    fields.chain(further.filter_map(Value::as_str))
}

/// What a tab keeps when `claude`, which runs in it, is written as its own
/// conversation (#289), as the window decides it: of two that change places
/// both stay, and one that was not resumed waits on.
fn keep_the_replaced(tab: &mut Value, claude: &ClaudeSessionInfo) {
    let text = |key: &str| tab[key].as_str().map(str::to_owned);
    // Only a tab with a second one that waits.
    let (Some(own), Some(waiting)) = (text(ID_FIELDS[0]), text(ID_FIELDS[1])) else {
        return;
    };
    if own == claude.id {
        return;
    }
    let not_resumed = tab["resume_pending"] == true || tab[OWN_WAITS] == true;
    if let Some(fields) = tab.as_object_mut() {
        fields.remove(OWN_WAITS);
    }
    let before = tab[FURTHER].as_array().cloned().unwrap_or_default();
    let taken_up = before.iter().any(|id| *id == claude.id.as_str());
    let mut further: Vec<Value> = before
        .into_iter()
        .filter(|id| *id != claude.id.as_str())
        .collect();
    let resumed = claude.resumed.as_deref();
    // One that went on in what runs is not another conversation.
    let went_on = resumed.is_some_and(|from| claude_session::names(from, &own));
    if own != waiting && !went_on {
        if waiting == claude.id {
            tab[ID_FIELDS[1]] = own.into();
        } else if not_resumed || taken_up {
            further.retain(|id| *id != own.as_str());
            further.insert(0, own.into());
            further.truncate(crate::waiting_ids::MOST_FURTHER);
        }
    }
    if let Some(fields) = tab.as_object_mut() {
        if further.is_empty() {
            fields.remove(FURTHER);
        } else {
            fields.insert(FURTHER.to_owned(), further.into());
        }
    }
}

/// Names every tab but one of those that still hold one id: only one of them
/// will resume it.
fn name_the_doubles(saved: &Value, missing: &mut Vec<String>) {
    // In the order of the profiles: the active one stands at its place.
    let mut desks: Vec<&Value> = saved["inactive"].as_array().into_iter().flatten().collect();
    let active = saved["profile_index"].as_u64().unwrap_or_default();
    let active = usize::try_from(active).unwrap_or_default().min(desks.len());
    desks.insert(active, saved);
    let mut tabs: Vec<&Value> = desks
        .into_iter()
        .flat_map(|desk| desk["workspaces"].as_array().into_iter().flatten())
        .flat_map(|workspace| workspace["tabs"].as_array().into_iter().flatten())
        .collect();
    // As the resume chooses: one that shows it comes before one that waits,
    // and one that was not resuming comes first.
    tabs.sort_by_key(|tab| {
        (
            !tab["claude_session_id"].is_string(),
            tab["resume_pending"] == true,
        )
    });
    let mut held = HashSet::new();
    for tab in tabs {
        let mut ids: Vec<&str> = ids_of(tab).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut double = false;
        for id in ids {
            double |= !held.insert(id);
        }
        let name = saved_name(tab);
        if double && !missing.contains(&name) {
            missing.push(name);
        }
    }
}

fn save_ids(
    status: &DaemonStatus,
    file: &Path,
    default_dir: &Path,
    table: Table,
) -> Result<Vec<String>, String> {
    let folders = |binding: &crate::profiles::Binding| {
        if binding.profile_id == crate::profiles::DEFAULT {
            Some(default_dir.to_owned())
        } else {
            binding.directory().map(|dir| dir.join("sessions"))
        }
    };
    let at = |desks: &[&Value]| places(status, desks);
    save_ids_keeping(
        status,
        file,
        &at,
        &folders,
        table,
        &claude_session::process_args,
        claude_session::starts(),
        false,
        false,
    )
}

/// [`save_ids`] for a caller that says itself where the tab of each session is
/// (`at`), where its session files are, what the arguments of a process are and
/// when it started.
/// A Claude session without a place is among the names that come back.
#[cfg(test)]
pub(crate) fn save_ids_at(
    status: &DaemonStatus,
    file: &Path,
    at: &dyn Fn(&[&Value]) -> HashMap<SessionId, Place>,
    sessions_dir: &dyn Fn(&crate::profiles::Binding) -> Option<PathBuf>,
    table: Table,
    args: &dyn Fn(u32) -> Vec<String>,
    starts: Starts,
) -> Result<Vec<String>, String> {
    save_ids_keeping(
        status,
        file,
        at,
        sessions_dir,
        table,
        args,
        starts,
        false,
        false,
    )
}

/// As [`save_ids_at`], keeping any existing `session_name` when `follow`
/// returns `None` and taking a found conversation when ancestry is unknown
/// (used by `move_in`, which never drops a name from the old app's file and
/// has no second try after stopping the old app).
#[allow(clippy::too_many_arguments)]
pub(crate) fn save_ids_at_keeping_names(
    status: &DaemonStatus,
    file: &Path,
    at: &dyn Fn(&[&Value]) -> HashMap<SessionId, Place>,
    sessions_dir: &dyn Fn(&crate::profiles::Binding) -> Option<PathBuf>,
    table: Table,
    args: &dyn Fn(u32) -> Vec<String>,
    starts: Starts,
) -> Result<Vec<String>, String> {
    save_ids_keeping(
        status,
        file,
        at,
        sessions_dir,
        table,
        args,
        starts,
        true,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn save_ids_keeping(
    status: &DaemonStatus,
    file: &Path,
    at: &dyn Fn(&[&Value]) -> HashMap<SessionId, Place>,
    sessions_dir: &dyn Fn(&crate::profiles::Binding) -> Option<PathBuf>,
    table: Table,
    args: &dyn Fn(u32) -> Vec<String>,
    starts: Starts,
    keep_existing_name: bool,
    accept_unknown_ancestry: bool,
) -> Result<Vec<String>, String> {
    let failed = |e: &dyn std::fmt::Display| format!("cannot use {}: {e}", file.display());
    // Through a link, so that the link stays one.
    let real = std::fs::canonicalize(file).map_err(|e| failed(&e))?;
    let bytes = std::fs::read(file).map_err(|e| failed(&e))?;
    let mut saved: Value = serde_json::from_slice(&bytes).map_err(|e| failed(&e))?;
    let desks: Vec<&Value> = std::iter::once(&saved)
        .chain(saved["inactive"].as_array().into_iter().flatten())
        .collect();
    let places = at(&desks);
    let children = Children::of(&table());
    if !children.is_read() {
        return Err("cannot list the processes".into());
    }
    let mut missing = Vec::new();
    let mut folders: HashMap<PathBuf, Folder> = HashMap::new();
    let mut transcripts = Transcripts::default();
    let mut changes: Vec<(Place, ClaudeSessionInfo, String)> = Vec::new();
    let mut unread: HashSet<Place> = HashSet::new();
    for info in &status.sessions {
        let dir = sessions_dir(&info.binding);
        let (Some(dir), Some(pid), None) = (dir, info.pid, info.exit) else {
            continue;
        };
        let folder = folders
            .entry(dir)
            .or_insert_with_key(|dir| Folder::load(dir).asking(&starts));
        let detected = if accept_unknown_ancestry {
            claude_session::detect_trees_for_move(&[pid], folder, &children, args, &mut transcripts)
        } else {
            claude_session::detect_trees(&[pid], folder, &children, args, &mut transcripts)
        };
        let Some(detection) = detected.and_then(|mut found| found.pop()) else {
            continue;
        };
        let place = places.get(&info.id);
        let tab = place.map(|&(d, w, t)| &desks[d]["workspaces"][w]["tabs"][t]);
        let has_id = tab.is_some_and(|tab| ID_FIELDS.iter().any(|key| tab[key].is_string()));
        let reports_claude =
            info.status.as_ref().and_then(|s| s.app.as_deref()) == Some("claude-code");
        let name = |found: Option<&str>| {
            let folder = info.folder.file_name().map(|n| n.to_string_lossy());
            tab.and_then(|tab| tab["session_name"].as_str())
                .or(found)
                .map(str::to_owned)
                .or_else(|| folder.map(std::borrow::Cow::into_owned))
                .unwrap_or_default()
        };
        if let (Detection::Unknown, Some(&place)) = (&detection, place) {
            unread.insert(place);
        }
        match detection {
            Detection::Found(claude) => match place {
                Some(&place) => {
                    let name = name(claude.name.as_deref());
                    changes.push((place, claude, name));
                }
                None => missing.push(name(claude.name.as_deref())),
            },
            Detection::Unknown if !has_id => missing.push(name(None)),
            Detection::Gone if reports_claude && !has_id => missing.push(name(None)),
            // Claude runs there, and what it shows cannot be told.
            Detection::Unsure(_) => missing.push(name(None)),
            // In doubt unless the saved id is one that no helper has.
            Detection::Helpers(ids) => {
                let saved = tab.and_then(|tab| tab["claude_session_id"].as_str());
                if saved.is_none_or(|saved| ids.iter().any(|id| id == saved)) {
                    missing.push(name(None));
                }
            }
            Detection::Unknown | Detection::Gone => {}
        }
    }
    // One conversation is in one tab: the one that shows it keeps the id.
    let mut shown: HashMap<&str, Place> = HashMap::new();
    let mut writes: Vec<(Place, Option<&ClaudeSessionInfo>)> = Vec::new();
    for (place, claude, name) in &changes {
        if shown.contains_key(claude.id.as_str()) {
            missing.push(name.clone());
        } else {
            shown.insert(&claude.id, *place);
            writes.push((*place, Some(claude)));
        }
    }
    for (d, desk) in desks.iter().enumerate() {
        let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
        for (w, workspace) in list(&desk["workspaces"]).iter().enumerate() {
            for (t, tab) in list(&workspace["tabs"]).iter().enumerate() {
                let place = (d, w, t);
                let elsewhere =
                    ids_of(tab).any(|id| shown.get(id).is_some_and(|&shown| shown != place));
                if elsewhere && !writes.iter().any(|(p, _)| *p == place) {
                    writes.push((place, None));
                    // Nothing says that its own conversation is another one.
                    if unread.contains(&place) {
                        missing.push(saved_name(tab));
                    }
                }
            }
        }
    }
    drop(desks);
    let mut changed = false;
    for ((d, w, t), claude) in writes {
        let desk = match d {
            0 => &mut saved,
            _ => &mut saved["inactive"][d - 1],
        };
        let tab = &mut desk["workspaces"][w]["tabs"][t];
        let Some(claude) = claude else {
            if let Some(tab) = tab.as_object_mut() {
                for key in ID_FIELDS {
                    let elsewhere = tab
                        .get(key)
                        .and_then(Value::as_str)
                        .and_then(|id| shown.get(id))
                        .is_some_and(|&shown| shown != (d, w, t));
                    if elsewhere {
                        changed |= tab.remove(key).is_some();
                    }
                }
                if let Some(further) = tab.get_mut(FURTHER).and_then(Value::as_array_mut) {
                    let before = further.len();
                    further.retain(|id| {
                        let shown = id.as_str().and_then(|id| shown.get(id));
                        shown.is_none_or(|&shown| shown == (d, w, t))
                    });
                    changed |= further.len() != before;
                }
            }
            continue;
        };
        let held = tab["claude_session_id"].as_str().map(str::to_owned);
        if held.as_deref() != Some(claude.id.as_str()) {
            keep_the_replaced(tab, claude);
            tab["claude_session_id"] = claude.id.clone().into();
            changed = true;
        }
        changed |=
            crate::pane_name::apply_saved_with(tab, claude, held.as_deref(), keep_existing_name);
    }
    name_the_doubles(&saved, &mut missing);
    if changed {
        let bytes = serde_json::to_vec_pretty(&saved).map_err(|e| failed(&e))?;
        crate::store::replace(&real, &bytes).map_err(|e| failed(&e))?;
    }
    Ok(missing)
}

/// A scanner with its thread. A pass runs there, at most once in each
/// [`SCAN_INTERVAL`] when asked for, and `on_change` is called for each tab that
/// changed.
pub(crate) struct ScanLoop {
    scanner: Arc<Scanner>,
    /// Dropped with the loop, which ends the thread.
    limiter: wake::Limiter,
}

impl ScanLoop {
    pub(crate) fn start(
        shells: Shells,
        on_change: impl Fn(SessionId) + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::start_every(PERIOD, shells, on_change)
    }

    /// As [`Self::start`], with its own time between the periodic passes.
    fn start_every(
        period: Duration,
        shells: Shells,
        on_change: impl Fn(SessionId) + Send + 'static,
    ) -> std::io::Result<Self> {
        let table = Arc::new(claude_session::list_pid_ppid);
        Self::start_with(period, shells, table, on_change)
    }

    /// As [`Self::start_every`], with its own process table.
    fn start_with(
        period: Duration,
        shells: Shells,
        table: Table,
        on_change: impl Fn(SessionId) + Send + 'static,
    ) -> std::io::Result<Self> {
        let mut scanner = Scanner::new(shells, table);
        scanner.rewalk = period;
        let scanner = Arc::new(scanner);
        let (ask, asked) = mpsc::channel::<()>();
        let held: Weak<Scanner> = Arc::downgrade(&scanner);
        std::thread::Builder::new()
            .name("claude scan".to_owned())
            .spawn(move || {
                // When a skipped wake is to be tried again.
                let mut due: Option<Instant> = None;
                loop {
                    let wait = due.map_or(period, |due| {
                        period.min(due.saturating_duration_since(Instant::now()))
                    });
                    let wake = asked.recv_timeout(wait);
                    if wake == Err(RecvTimeoutError::Disconnected) {
                        break;
                    }
                    let Some(scanner) = held.upgrade() else {
                        break;
                    };
                    let again = due.is_some_and(|due| Instant::now() >= due);
                    let changed = if wake.is_ok() || again {
                        let (changed, later) = scanner.wake_scan();
                        due = later;
                        changed
                    } else {
                        scanner.periodic()
                    };
                    let agys = scanner.agy_pass();
                    let also = agys.into_iter().filter(|id| !changed.contains(id));
                    let also: Vec<_> = also.collect();
                    for session in changed.into_iter().chain(also) {
                        on_change(session);
                    }
                }
            })?;
        // The limiter may call this on the caller's thread, so it only asks.
        let limiter = wake::Limiter::new(SCAN_INTERVAL, move || {
            let _ = ask.send(());
        })?;
        Ok(Self { scanner, limiter })
    }

    pub(crate) fn scanner(&self) -> &Arc<Scanner> {
        &self.scanner
    }

    /// Asks for a pass and returns at once. Requests that come close together
    /// share one pass.
    pub(crate) fn request(&self) {
        self.limiter.request();
    }
}

#[cfg(test)]
#[path = "claude_scan_walks_tests.rs"]
mod walks_tests;

#[cfg(test)]
#[path = "claude_scan_cost_tests.rs"]
mod cost_tests;

#[cfg(test)]
#[path = "claude_scan_ended_tests.rs"]
mod ended_tests;

#[cfg(test)]
#[path = "claude_scan_inner_tests.rs"]
mod inner_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ExitStatus;
    use std::fs;

    #[test]
    fn the_shells_of_the_agy_pass_go_with_their_tabs_and_their_daemon() {
        let shells: Shells = Arc::new(|| {
            let shell = Shell {
                pid: 1,
                ended: false,
            };
            Some(HashMap::from([(7, shell), (8, shell), (9, shell)]))
        });
        let scanner = Scanner::new(shells, Arc::new(Vec::new));
        let slot = agy_scan::Slot::default();
        let other = agy_scan::Slot::default();
        scanner.watch_agy(7, Arc::clone(&slot));
        scanner.watch_agy(8, Arc::clone(&other));
        scanner.agy_pass();
        let known = |scanner: &Scanner| {
            let mut ids: Vec<_> = scanner.agy().shells.keys().copied().collect();
            ids.sort_unstable();
            ids
        };
        // Also none of a session that no tab has.
        assert_eq!(known(&scanner), [7, 8]);
        drop(other);
        scanner.agy_pass();
        assert_eq!(known(&scanner), [7]);
        scanner.unreachable.store(true, Ordering::SeqCst);
        scanner.agy_pass();
        assert!(known(&scanner).is_empty());
    }

    #[test]
    fn doubles_across_both_fields() {
        let saved = serde_json::json!({ "workspaces": [{ "tabs": [
            { "folder": "/waits", "waiting_claude_session_id": "x" },
            { "folder": "/shows", "claude_session_id": "x",
              "waiting_claude_session_id": "x" },
            { "folder": "/other", "claude_session_id": "y" },
            { "folder": "/also-waits", "waiting_claude_session_id": "y" },
        ] }] });
        let mut missing = Vec::new();
        name_the_doubles(&saved, &mut missing);
        assert_eq!(missing, ["waits", "also-waits"]);
    }

    #[test]
    fn further_ids_are_doubles_too() {
        let saved = serde_json::json!({ "workspaces": [{ "tabs": [
            { "folder": "/waits", "waiting_claude_session_id": "x",
              "further_waiting_session_ids": ["y"] },
            { "folder": "/shows", "claude_session_id": "y" },
        ] }] });
        let mut missing = Vec::new();
        name_the_doubles(&saved, &mut missing);
        assert_eq!(missing, ["waits"]);
    }

    /// As `also_holding` orders them: by the profiles, not the active one
    /// first. The tab that is named is the one that loses the id.
    #[test]
    fn doubles_are_named_in_the_order_of_the_profiles() {
        let desk = |name: &str| {
            serde_json::json!({ "workspaces": [{ "tabs": [
                { "folder": name, "claude_session_id": "x" },
            ] }] })
        };
        let mut saved = desk("/second");
        saved["profile_index"] = 1.into();
        saved["inactive"] = serde_json::json!([desk("/first")]);
        let mut missing = Vec::new();
        name_the_doubles(&saved, &mut missing);
        assert_eq!(missing, ["second"]);
    }

    pub(super) fn scratch(label: &str) -> PathBuf {
        let dir = PathBuf::from(format!(
            "/tmp/hg-claude-scan-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(super) fn info(id: &str, name: Option<&str>) -> ClaudeSessionInfo {
        ClaudeSessionInfo {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        }
    }

    pub(super) fn slot(value: Option<ClaudeSessionInfo>) -> Slot {
        Arc::new(Mutex::new(value))
    }

    pub(super) fn value(slot: &Slot) -> Option<ClaudeSessionInfo> {
        slot.lock().unwrap().clone()
    }

    /// A daemon that answers with these shell pids.
    fn daemon(pids: &[(SessionId, u32)]) -> Shells {
        listed(
            &pids
                .iter()
                .map(|&(id, pid)| (id, pid, None))
                .collect::<Vec<_>>(),
        )
    }

    /// A daemon that answers with these shells: their pids, and how they ended.
    pub(super) fn listed(shells: &[(SessionId, u32, Option<ExitStatus>)]) -> Shells {
        let sessions = shells.iter().map(|&(id, pid, exit)| SessionInfo {
            binding: crate::profiles::Binding::default(),
            id,
            tab_id: None,
            workspace: "home".to_owned(),
            folder: PathBuf::from("/p"),
            branch: None,
            fallback: None,
            pid: Some(pid),
            exit,
            status: None,
            user_input_seq: 0,
        });
        let status = DaemonStatus {
            protocol_version: 1,
            daemon_pid: 1,
            uptime_secs: 1,
            sessions: sessions.collect(),
            layout: None,
        };
        Arc::new(move || Some(shells_of(&status)))
    }

    /// A daemon that cannot be asked.
    fn lost_daemon() -> Shells {
        Arc::new(|| None)
    }

    /// Three shells, each the root of a tree with one child: 100 and its child
    /// 101, 200 and its child 201, 300 and its child 301.
    fn three_trees() -> Table {
        Arc::new(|| {
            vec![
                (100, 1),
                (101, 100),
                (200, 1),
                (201, 200),
                (300, 1),
                (301, 300),
            ]
        })
    }

    pub(super) fn scanner_for(dir: &std::path::Path, shells: Shells) -> Scanner {
        let scanner = Scanner::new(shells, three_trees());
        scanner.set_dir(dir.to_path_buf());
        scanner.set_names(Arc::new(|pid| {
            claude_session::process_name(pid)
                .or_else(|| matches!(pid, 100 | 200 | 300).then(|| b"zsh".to_vec()))
        }));
        scanner
    }

    #[test]
    fn one_walk_serves_every_tab() {
        let dir = scratch("one-walk");
        fs::write(
            dir.join("101.json"),
            br#"{"sessionId":"sess-a","name":"alpha"}"#,
        )
        .unwrap();
        fs::write(dir.join("201.json"), br#"{"sessionId":"sess-b"}"#).unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100), (2, 200), (3, 300)]));
        let (a, b, c) = (slot(None), slot(None), slot(None));
        scanner.register(1, Arc::clone(&a));
        scanner.register(2, Arc::clone(&b));
        scanner.register(3, Arc::clone(&c));

        // The third is told too: now it is known to have none.
        assert_eq!(scanner.scan(), vec![1, 2, 3]);
        assert_eq!(value(&a), Some(info("sess-a", Some("alpha"))));
        assert_eq!(value(&b), Some(info("sess-b", None)));
        assert_eq!(value(&c), None);
        assert_eq!(scanner.walks(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Writes a session file that did not change for a while.
    fn write_old(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        let then = SystemTime::now() - Duration::from_secs(60);
        file.set_modified(then).unwrap();
    }

    fn count(what: &'static std::thread::LocalKey<std::cell::Cell<usize>>) -> usize {
        what.with(std::cell::Cell::get)
    }

    #[test]
    fn a_pass_builds_one_map_of_the_processes_for_the_tabs_of_all_profiles() {
        use crate::claude_session::counted::MAPS;
        let (dir, other) = (scratch("one-map"), scratch("one-map-other"));
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        fs::write(other.join("301.json"), br#"{"sessionId":"sess-c"}"#).unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100), (2, 200), (3, 300)]));
        let (a, b, c) = (slot(None), slot(None), slot(None));
        scanner.register(1, Arc::clone(&a));
        scanner.register(2, Arc::clone(&b));
        scanner.register_in(3, Arc::clone(&c), Some(other.clone()));
        let before = count(&MAPS);
        scanner.scan();
        assert_eq!(value(&a), Some(info("sess-a", None)));
        assert_eq!(value(&b), None);
        assert_eq!(value(&c), Some(info("sess-c", None)));
        assert_eq!(count(&MAPS) - before, 1);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn a_pass_reads_only_the_session_files_that_changed() {
        use crate::claude_session::counted::READS;
        let dir = scratch("one-read");
        for pid in [101, 201, 301] {
            let body = format!(r#"{{"sessionId":"sess-{pid}"}}"#);
            write_old(&dir.join(format!("{pid}.json")), &body);
        }
        let scanner = scanner_for(&dir, daemon(&[(1, 100), (2, 200), (3, 300)]));
        let slots = [slot(None), slot(None), slot(None)];
        for (id, slot) in (1..).zip(&slots) {
            scanner.register(id, Arc::clone(slot));
        }
        let before = count(&READS);
        assert_eq!(scanner.scan(), vec![1, 2, 3]);
        assert_eq!(count(&READS) - before, 3);
        // As long as before, and as old.
        write_old(&dir.join("201.json"), r#"{"sessionId":"sess-new"}"#);
        assert_eq!(scanner.scan(), vec![2]);
        assert_eq!(value(&slots[1]), Some(info("sess-new", None)));
        assert_eq!(count(&READS) - before, 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pass_asks_the_daemon_once_for_every_tab() {
        let dir = scratch("one-query");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let shells: Shells = {
            let asked = Arc::clone(&asked);
            let pids = daemon(&[(1, 100), (2, 200), (3, 300)]);
            Arc::new(move || {
                asked.fetch_add(1, Ordering::SeqCst);
                pids()
            })
        };
        let scanner = scanner_for(&dir, shells);
        // The window holds these slots, as it holds the tabs.
        let held: Vec<Slot> = (1..=3)
            .map(|id| {
                let s = slot(None);
                scanner.register(id, Arc::clone(&s));
                s
            })
            .collect();

        scanner.scan();
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        drop(held);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pass_without_session_files_walks_nothing() {
        let dir = scratch("no-files");
        let scanner = scanner_for(&dir, daemon(&[(1, 100)]));
        let a = slot(None);
        scanner.register(1, Arc::clone(&a));

        assert_eq!(scanner.scan(), vec![1]);
        assert!(scanner.scan().is_empty(), "once");
        assert_eq!(value(&a), None);
        assert_eq!(scanner.walks(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_detection_failure_keeps_the_known_id() {
        let dir = scratch("failure");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100)]));
        let a = slot(None);
        scanner.register(1, Arc::clone(&a));
        assert_eq!(scanner.scan(), vec![1]);

        // Claude is still running, but its file is half written for a moment.
        fs::write(dir.join("101.json"), b"{\"sessionId\":").unwrap();
        assert!(scanner.scan().is_empty());
        assert_eq!(value(&a), Some(info("sess-a", None)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ending_claude_clears_the_id() {
        let dir = scratch("ended");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100)]));
        let a = slot(None);
        scanner.register(1, Arc::clone(&a));
        assert_eq!(scanner.scan(), vec![1]);

        fs::remove_file(dir.join("101.json")).unwrap();
        assert_eq!(scanner.scan(), vec![1]);
        assert_eq!(value(&a), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_rename_is_seen() {
        let dir = scratch("rename");
        fs::write(
            dir.join("101.json"),
            br#"{"sessionId":"sess-a","name":"old"}"#,
        )
        .unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100)]));
        let a = slot(None);
        scanner.register(1, Arc::clone(&a));
        assert_eq!(scanner.scan(), vec![1]);

        fs::write(
            dir.join("101.json"),
            br#"{"sessionId":"sess-a","name":"new"}"#,
        )
        .unwrap();
        assert_eq!(scanner.scan(), vec![1]);
        assert_eq!(value(&a), Some(info("sess-a", Some("new"))));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lost_daemon_changes_nothing_and_is_reported() {
        let dir = scratch("lost-daemon");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        let a = slot(None);
        let known = scanner_for(&dir, daemon(&[(1, 100)]));
        known.register(1, Arc::clone(&a));
        assert_eq!(known.scan(), vec![1]);
        assert!(!known.unreachable());

        // The daemon stops, and Claude's file goes with its shell.
        let lost = scanner_for(&dir, lost_daemon());
        lost.register(1, Arc::clone(&a));
        fs::remove_file(dir.join("101.json")).unwrap();
        assert!(lost.scan().is_empty());
        assert!(lost.unreachable());
        assert_eq!(value(&a), Some(info("sess-a", None)));
        assert_eq!(lost.walks(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_tab_whose_live_view_is_gone_is_forgotten() {
        let dir = scratch("forgotten");
        let scanner = scanner_for(&dir, daemon(&[(1, 100)]));
        // Only the scanner holds this slot, as after the window dropped the tab.
        scanner.register(1, slot(None));
        assert_eq!(scanner.tab_count(), 1);

        assert!(scanner.scan().is_empty());
        assert_eq!(scanner.tab_count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Waits until the window was told and `slot` holds the session. A pass
    /// that ran before the file was written tells that there is none first.
    fn told_until(rx: &std::sync::mpsc::Receiver<SessionId>, slot: &Slot, missing: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert_eq!(rx.recv_timeout(left), Ok(1), "{missing}");
            if value(slot) == Some(info("sess-a", None)) {
                return;
            }
        }
    }

    #[test]
    fn a_burst_of_requests_is_one_pass_and_a_later_change_is_caught() {
        // This process is the shell: the real process table has it as a root.
        let me = std::process::id();
        let dir = scratch("burst");
        let (tx, rx) = std::sync::mpsc::channel::<SessionId>();
        let lp = ScanLoop::start(daemon(&[(1, me)]), move |id| {
            let _ = tx.send(id);
        })
        .unwrap();
        let a = slot(None);
        lp.scanner().register(1, Arc::clone(&a));
        lp.scanner().set_dir(dir.clone());
        for _ in 0..5 {
            lp.request();
        }
        // The change comes after the requests, with no request of its own.
        fs::write(dir.join(format!("{me}.json")), br#"{"sessionId":"sess-a"}"#).unwrap();
        told_until(&rx, &a, "the trailing pass did not run");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_file_that_no_output_follows_is_still_found() {
        // A tab that is not shown wakes the window once, and then no more.
        let me = std::process::id();
        let dir = scratch("periodic");
        let (tx, rx) = std::sync::mpsc::channel::<SessionId>();
        let lp = ScanLoop::start_every(Duration::from_millis(100), daemon(&[(1, me)]), move |id| {
            let _ = tx.send(id);
        })
        .unwrap();
        lp.scanner().set_dir(dir.clone());
        lp.scanner().set_names(Arc::new(|pid| {
            claude_session::process_name(pid).or_else(|| (pid == 100).then(|| b"zsh".to_vec()))
        }));
        let a = slot(None);
        lp.scanner().register(1, Arc::clone(&a));
        // No request at all.
        fs::write(dir.join(format!("{me}.json")), br#"{"sessionId":"sess-a"}"#).unwrap();
        told_until(&rx, &a, "no periodic pass found it");
        // Nothing changes, so the window is not woken again.
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_periodic_pass_walks_only_when_the_session_files_or_tabs_changed() {
        let dir = scratch("stable");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100), (2, 200)]));
        let a = slot(None);
        scanner.register(1, Arc::clone(&a));
        assert_eq!(scanner.periodic(), vec![1]);
        for _ in 0..5 {
            assert!(scanner.periodic().is_empty());
        }
        assert_eq!(scanner.walks(), 1, "stable tabs cost no walk");

        // `/clear` in the same Claude: the file has another id.
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-after-clear"}"#).unwrap();
        assert_eq!(scanner.periodic(), vec![1]);
        let b = slot(None);
        fs::write(dir.join("201.json"), br#"{"sessionId":"sess-b"}"#).unwrap();
        scanner.register(2, Arc::clone(&b));
        assert_eq!(scanner.periodic(), vec![2]);
        assert_eq!(scanner.walks(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_scan_that_hangs_keeps_no_caller_waiting_and_ends_once_as_late() {
        let dir = scratch("hang");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        let (entered, hanging) = mpsc::channel::<()>();
        let shells: Shells = Arc::new(move || {
            let _ = entered.send(());
            let _ = held.lock().unwrap().recv();
            daemon(&[(1, 100)])()
        });
        let scanner = Arc::new(scanner_for(&dir, shells));
        let a = slot(None);
        scanner.register(1, Arc::clone(&a));
        let (tx, rx) = mpsc::channel();

        let began = Instant::now();
        // The limit is long, so that a caller that waited for it is told apart
        // from a thread that was late (#487).
        scanner.scan_within(Duration::from_secs(3), move |outcome| {
            tx.send(outcome).unwrap();
        });
        assert!(began.elapsed() < Duration::from_secs(2));
        hanging.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)),
            Ok(ScanOutcome::TimedOut)
        );

        // The pass goes on after that. It changes nothing and says nothing.
        release.send(()).unwrap();
        drop(release);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected),
            "done is called once"
        );
        let _wait = scanner.state.lock().unwrap();
        assert_eq!(value(&a), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_scan_says_what_changed_and_what_it_could_not_tell() {
        let dir = scratch("outcome");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        fs::write(dir.join("201.json"), b"{").unwrap();
        let end = |scanner: &Arc<Scanner>| {
            let (tx, rx) = mpsc::channel();
            scanner.scan_within(Duration::from_secs(5), move |outcome| {
                tx.send(outcome).unwrap();
            });
            rx.recv_timeout(Duration::from_secs(10)).unwrap()
        };
        let scanner = Arc::new(scanner_for(&dir, daemon(&[(1, 100), (2, 200)])));
        let (a, b) = (slot(None), slot(None));
        scanner.register(1, Arc::clone(&a));
        scanner.register(2, Arc::clone(&b));
        assert_eq!(
            end(&scanner),
            ScanOutcome::Done(Pass {
                changed: vec![1],
                unsure: vec![2],
            })
        );
        let lost = Arc::new(scanner_for(&dir, lost_daemon()));
        let c = slot(None);
        lost.register(1, Arc::clone(&c));
        assert_eq!(end(&lost), ScanOutcome::Unavailable);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_wake_walks_again_only_when_something_changed() {
        let dir = scratch("wake-skip");
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(dir.join("projects/-p")).unwrap();
        let talk = dir.join("projects/-p/fg.jsonl");
        fs::write(&talk, "{\"type\":\"user\"}\n").unwrap();
        fs::write(dir.join("projects/-p/job.jsonl"), "{}\n").unwrap();
        fs::write(sessions.join("101.json"), br#"{"sessionId":"fg"}"#).unwrap();
        let scanner = scanner_for(&sessions, daemon(&[(1, 100)]));
        let a = slot(None);
        scanner.register(1, Arc::clone(&a));
        assert_eq!(scanner.scan(), vec![1]);
        assert!(scanner.scan().is_empty());
        assert_eq!(scanner.walks(), 1);
        // The transcript counts too.
        fs::write(
            &talk,
            "{\"type\":\"continued-in\",\"continuedInSessionId\":\"job\"}\n",
        )
        .unwrap();
        assert_eq!(scanner.periodic(), vec![1]);
        assert_eq!(value(&a), Some(info("job", None)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_skipped_wake_is_tried_again_once() {
        let dir = scratch("retry");
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let table: Table = {
            let alive = Arc::clone(&alive);
            Arc::new(move || {
                let mut edges = vec![(100, 1)];
                if alive.load(Ordering::SeqCst) {
                    edges.push((101, 100));
                }
                edges
            })
        };
        let (tx, rx) = mpsc::channel();
        let period = Duration::from_secs(3);
        let lp = ScanLoop::start_with(period, daemon(&[(1, 100)]), table, move |id| {
            let _ = tx.send(id);
        })
        .unwrap();
        lp.scanner().set_dir(dir.clone());
        lp.scanner().set_names(Arc::new(|pid| {
            claude_session::process_name(pid).or_else(|| (pid == 100).then(|| b"zsh".to_vec()))
        }));
        let a = slot(None);
        lp.scanner().register(1, Arc::clone(&a));
        lp.request();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(1));
        // Claude crashes and its file stays. The one wake of that comes too
        // soon after the last walk.
        alive.store(false, Ordering::SeqCst);
        lp.request();
        assert_eq!(rx.recv_timeout(period * 2), Ok(1), "not tried again");
        assert_eq!(value(&a), None);
        // Tried again once, and not on and on.
        std::thread::sleep(period * 2);
        assert_eq!(lp.scanner().walks(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_tab_is_unknown_until_a_pass_could_say_what_runs_in_it() {
        let dir = scratch("unknown");
        fs::write(dir.join("101.json"), b"{\"sessionId\":").unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100), (2, 200)]));
        let (a, b) = (slot(None), slot(None));
        scanner.register(1, Arc::clone(&a));
        scanner.register(2, Arc::clone(&b));
        assert!(scanner.unknown(1) && scanner.unknown(2));
        scanner.scan();
        assert!(scanner.unknown(1), "a half written file says nothing");
        assert!(!scanner.unknown(2));
        fs::write(dir.join("101.json"), br#"{"sessionId":"sess-a"}"#).unwrap();
        scanner.scan();
        assert!(!scanner.unknown(1));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pass_puts_the_tabs_claude_over_a_headless_id_and_takes_nothing_for_one_alone() {
        let dir = scratch("helpers");
        fs::write(
            dir.join("101.json"),
            br#"{"sessionId":"sess-p","entrypoint":"sdk-cli"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("201.json"),
            br#"{"sessionId":"sess-p2","entrypoint":"sdk-cli"}"#,
        )
        .unwrap();
        fs::write(dir.join("100.json"), br#"{"sessionId":"sess-parent"}"#).unwrap();
        let scanner = scanner_for(&dir, daemon(&[(1, 100), (2, 200)]));
        // Tab 1 had the wrong id already.
        let (a, b) = (slot(Some(info("sess-p", None))), slot(None));
        scanner.register(1, Arc::clone(&a));
        scanner.register(2, Arc::clone(&b));
        assert_eq!(scanner.scan(), vec![1]);
        assert_eq!(value(&a), Some(info("sess-parent", None)));
        assert_eq!(value(&b), None);
        assert!(scanner.unknown(2), "a helper alone says nothing");
        // Nothing to try again: the next timed pass does not walk.
        assert!(scanner.periodic().is_empty());
        assert_eq!(scanner.walks(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    mod save {
        use super::*;
        use crate::daemon::DaemonStatus;
        use serde_json::{json, Value};
        use std::path::Path;

        fn save_ids(
            status: &DaemonStatus,
            file: &Path,
            default_dir: &Path,
            table: Table,
        ) -> Result<Vec<String>, String> {
            let mut names = HashMap::new();
            for s in &status.sessions {
                if let Some(pid) = s.pid {
                    names.insert(pid, b"zsh".to_vec());
                }
            }
            claude_session::set_test_process_names(Some(names));
            let res = super::save_ids(status, file, default_dir, table);
            claude_session::set_test_process_names(None);
            res
        }

        /// A session as protocol 1 reports it: no tab id and no binding.
        fn session(id: u64, pid: u32, folder: &str) -> Value {
            json!({ "id": id, "workspace": "home", "folder": folder, "branch": null,
                    "fallback": null, "pid": pid, "exit": null, "status": null,
                    "user_input_seq": 0 })
        }

        fn status(sessions: Vec<Value>, layout: Option<Value>) -> DaemonStatus {
            serde_json::from_value(json!({ "protocol_version": 1, "daemon_pid": 1,
                "uptime_secs": 1, "sessions": sessions, "layout": layout }))
            .unwrap()
        }

        fn layout(tabs: &[(&str, u64)]) -> Value {
            let tabs: Vec<_> = tabs
                .iter()
                .map(|(folder, live)| json!({ "folder": folder, "live": live }))
                .collect();
            json!({ "selected": 0, "workspaces": [
                { "name": "home", "folder": null, "selected": 0, "tabs": tabs }] })
        }

        fn write(dir: &Path, tabs: Value) -> std::path::PathBuf {
            let file = dir.join("workspaces.json");
            let saved = json!({ "version": 1, "selected": 0, "kept": { "as": "it was" },
                "workspaces": [{ "name": "home", "folder": null, "selected": 0, "tabs": tabs }] });
            fs::write(&file, saved.to_string()).unwrap();
            file
        }

        fn tabs(file: &Path) -> Value {
            let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
            assert_eq!(saved["kept"], json!({ "as": "it was" }));
            saved["workspaces"][0]["tabs"].clone()
        }

        fn claude(dir: &Path, pid: u32, id: &str) {
            fs::write(
                dir.join(format!("{pid}.json")),
                json!({ "sessionId": id }).to_string(),
            )
            .unwrap();
        }

        #[test]
        fn two_tabs_of_one_folder_get_their_own_ids_by_the_layout() {
            let dir = scratch("save-layout");
            claude(&dir, 101, "sess-a");
            claude(&dir, 201, "sess-b");
            let file = write(
                &dir,
                json!([{ "folder": "/p", "pinned": true },
                       { "folder": "/p", "claude_session_id": "sess-old" }]),
            );
            // The daemon lists them in the other order.
            let status = status(
                vec![session(2, 200, "/p"), session(1, 100, "/p")],
                Some(layout(&[("/p", 1), ("/p", 2)])),
            );
            assert_eq!(
                save_ids(&status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(
                tabs(&file),
                json!([{ "folder": "/p", "pinned": true, "claude_session_id": "sess-a" },
                       { "folder": "/p", "claude_session_id": "sess-b" }])
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_tab_that_cannot_be_told_apart_is_reported_and_not_guessed() {
            let dir = scratch("save-guess");
            claude(&dir, 101, "sess-a");
            claude(&dir, 201, "sess-b");
            claude(&dir, 301, "sess-c");
            let before = json!([{ "folder": "/p" }, { "folder": "/p" }, { "folder": "/q" }]);
            let file = write(&dir, before);
            let status = status(
                vec![
                    session(1, 100, "/p"),
                    session(2, 200, "/p"),
                    session(3, 300, "/q"),
                ],
                None,
            );
            let missing = save_ids(&status, &file, &dir, three_trees()).unwrap();
            // A folder says nothing: a shell may have gone to another tab's.
            assert_eq!(missing, ["p", "p", "q"]);
            assert_eq!(
                tabs(&file),
                json!([{ "folder": "/p" }, { "folder": "/p" }, { "folder": "/q" }])
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn what_cannot_be_read_keeps_the_saved_id_and_a_claude_without_one_is_named() {
            let dir = scratch("save-unreadable");
            fs::write(dir.join("101.json"), b"{").unwrap();
            fs::write(dir.join("201.json"), b"{").unwrap();
            let file = write(
                &dir,
                json!([{ "folder": "/p", "claude_session_id": "sess-kept" },
                       { "folder": "/q", "session_name": "fix it" },
                       { "folder": "/r", "claude_session_id": "sess-ended" }]),
            );
            let mut third = session(3, 300, "/r");
            third["status"] = Value::Null;
            let status = status(
                vec![session(1, 100, "/p"), session(2, 200, "/q"), third],
                Some(layout(&[("/p", 1), ("/q", 2), ("/r", 3)])),
            );
            let missing = save_ids(&status, &file, &dir, three_trees()).unwrap();
            assert_eq!(missing, ["fix it"]);
            assert_eq!(tabs(&file)[0]["claude_session_id"], "sess-kept");
            // Only ids are added or changed; none is taken away.
            assert_eq!(tabs(&file)[2]["claude_session_id"], "sess-ended");
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_file_that_the_process_did_not_write_adds_no_id_and_takes_none_away() {
            let dir = scratch("save-reused");
            for (pid, id) in [(101, "old-a"), (201, "old-b"), (301, "sess-c")] {
                claude(&dir, pid, id);
            }
            let file = write(
                &dir,
                json!([{ "folder": "/p", "claude_session_id": "sess-kept" },
                       { "folder": "/q", "session_name": "fix it" },
                       { "folder": "/r" }]),
            );
            let status = status(
                vec![
                    session(1, 100, "/p"),
                    session(2, 200, "/q"),
                    session(3, 300, "/r"),
                ],
                Some(layout(&[("/p", 1), ("/q", 2), ("/r", 3)])),
            );
            let mut names = HashMap::new();
            for pid in [100, 200, 300] {
                names.insert(pid, b"zsh".to_vec());
            }
            claude_session::set_test_process_names(Some(names));
            let missing = save_ids_at(
                &status,
                &file,
                &|desks| places(&status, desks),
                &|_| Some(dir.clone()),
                three_trees(),
                &|_| Vec::new(),
                // Only the third can be asked.
                Arc::new(|pid| (pid == 301).then_some(0)),
            );
            claude_session::set_test_process_names(None);
            assert_eq!(missing, Ok(vec!["fix it".to_owned()]));
            let tabs = tabs(&file);
            assert_eq!(tabs[0]["claude_session_id"], "sess-kept");
            assert!(tabs[1]["claude_session_id"].is_null());
            assert_eq!(tabs[2]["claude_session_id"], "sess-c");
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_tab_that_cannot_be_read_and_loses_the_shown_id_is_named() {
            let dir = scratch("save-lost");
            claude(&dir, 101, "sess-b");
            fs::write(dir.join("201.json"), b"{").unwrap();
            let file = write(
                &dir,
                json!([{ "folder": "/p" },
                       { "folder": "/q", "claude_session_id": "sess-b", "session_name": "a" }]),
            );
            let status = status(
                vec![session(1, 100, "/p"), session(2, 200, "/q")],
                Some(layout(&[("/p", 1), ("/q", 2)])),
            );
            let missing = save_ids(&status, &file, &dir, three_trees()).unwrap();
            assert_eq!(missing, ["a"]);
            assert!(tabs(&file)[1]["claude_session_id"].is_null());
            fs::remove_dir_all(&dir).unwrap();
        }

        /// The ids of the one saved tab after a stop that saw `running` in it.
        fn stopped_with(name: &str, mut tab: Value, running: &str) -> Value {
            let dir = scratch(name);
            claude(&dir, 101, running);
            tab["folder"] = "/p".into();
            let file = write(&dir, json!([tab]));
            let status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            assert_eq!(
                save_ids(&status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            let tab = tabs(&file)[0].clone();
            fs::remove_dir_all(&dir).unwrap();
            json!([
                tab["claude_session_id"],
                tab["waiting_claude_session_id"],
                tab["further_waiting_session_ids"]
            ])
        }

        /// A stop writes what runs into the tab, and keeps what the tab had and
        /// did not resume (#289).
        #[test]
        fn a_stop_loses_no_conversation_of_a_tab_with_two() {
            let two = |more: Value| {
                let mut tab = json!({ "claude_session_id": "a",
                                      "waiting_claude_session_id": "w" });
                for (key, value) in more.as_object().unwrap() {
                    tab[key] = value.clone();
                }
                tab
            };
            // The one that waits runs: the two change places.
            for more in [json!({ "resume_pending": true }), json!({})] {
                let got = stopped_with("save-swap", two(more), "w");
                assert_eq!(got, json!(["w", "a", null]));
            }
            // A third one runs, and the own one was not resumed.
            for more in [
                json!({ "resume_pending": true }),
                json!({ "own_waits": true }),
            ] {
                let got = stopped_with("save-third", two(more), "c");
                assert_eq!(got, json!(["c", "w", ["a"]]));
            }
            // A further one runs: it is taken up.
            let tab = two(json!({ "further_waiting_session_ids": ["f"] }));
            let got = stopped_with("save-further", tab, "f");
            assert_eq!(got, json!(["f", "w", ["a"]]));
        }

        #[test]
        fn two_tabs_that_keep_one_id_without_proof_are_not_silent() {
            let dir = scratch("save-both");
            fs::write(dir.join("101.json"), b"{").unwrap();
            fs::write(dir.join("201.json"), b"{").unwrap();
            let file = write(
                &dir,
                json!([{ "folder": "/p", "claude_session_id": "sess-x", "session_name": "a" },
                       { "folder": "/q", "claude_session_id": "sess-x", "session_name": "b" }]),
            );
            let status = status(
                vec![session(1, 100, "/p"), session(2, 200, "/q")],
                Some(layout(&[("/p", 1), ("/q", 2)])),
            );
            let missing = save_ids(&status, &file, &dir, three_trees()).unwrap();
            assert_eq!(missing, ["b"]);
            fs::remove_dir_all(&dir).unwrap();
        }

        fn helper(dir: &Path, pid: u32, id: &str) {
            fs::write(
                dir.join(format!("{pid}.json")),
                json!({ "sessionId": id, "entrypoint": "sdk-cli", "startedAt": 9 }).to_string(),
            )
            .unwrap();
        }

        #[test]
        fn a_saved_headless_id_is_replaced_by_the_id_of_the_tabs_claude() {
            let dir = scratch("save-wrong");
            claude(&dir, 100, "sess-parent");
            helper(&dir, 101, "sess-p");
            let file = write(
                &dir,
                json!([{ "folder": "/p", "claude_session_id": "sess-p" }]),
            );
            let status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            assert_eq!(
                save_ids(&status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["claude_session_id"], "sess-parent");
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_tab_with_only_a_headless_session_keeps_its_id_and_is_named_if_that_is_in_doubt() {
            let dir = scratch("save-only-bg");
            helper(&dir, 101, "sess-p1");
            helper(&dir, 201, "sess-p2");
            helper(&dir, 301, "sess-p3");
            let file = write(
                &dir,
                json!([{ "folder": "/p", "claude_session_id": "sess-p1" },
                       { "folder": "/q", "claude_session_id": "sess-other" },
                       { "folder": "/r" }]),
            );
            let status = status(
                vec![
                    session(1, 100, "/p"),
                    session(2, 200, "/q"),
                    session(3, 300, "/r"),
                ],
                Some(layout(&[("/p", 1), ("/q", 2), ("/r", 3)])),
            );
            let missing = save_ids(&status, &file, &dir, three_trees()).unwrap();
            assert_eq!(missing, ["p", "r"]);
            assert_eq!(tabs(&file)[0]["claude_session_id"], "sess-p1");
            assert_eq!(tabs(&file)[1]["claude_session_id"], "sess-other");
            assert!(tabs(&file)[2]["claude_session_id"].is_null());
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_saved_id_of_another_tabs_conversation_is_put_right_and_no_id_stays_twice() {
            let root = scratch("save-twice");
            let dir = root.join("sessions");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(root.join("projects/-p")).unwrap();
            fs::write(root.join("projects/-p/job.jsonl"), "{}").unwrap();
            fs::write(
                root.join("projects/-p/old.jsonl"),
                json!({ "type": "continued-in", "continuedInSessionId": "job" }).to_string(),
            )
            .unwrap();
            fs::write(
                dir.join("201.json"),
                json!({ "sessionId": "old", "parkedJobId": "j1" }).to_string(),
            )
            .unwrap();
            // The job runs under the first tab, which has no Claude any more.
            fs::write(
                dir.join("101.json"),
                json!({ "sessionId": "job", "kind": "bg", "jobId": "j1" }).to_string(),
            )
            .unwrap();
            let file = write(
                &dir,
                json!([{ "folder": "/p", "claude_session_id": "job" },
                       { "folder": "/q", "claude_session_id": "old" },
                       { "folder": "/r", "claude_session_id": "job" }]),
            );
            let status = status(
                vec![session(1, 100, "/p"), session(2, 200, "/q")],
                Some(layout(&[("/p", 1), ("/q", 2), ("/r", 0)])),
            );
            assert_eq!(
                save_ids(&status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert!(tabs(&file)[0]["claude_session_id"].is_null());
            assert_eq!(tabs(&file)[1]["claude_session_id"], "job");
            assert!(tabs(&file)[2]["claude_session_id"].is_null());
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn a_shell_that_went_to_another_tabs_folder_writes_nothing_there() {
            let dir = scratch("save-cd");
            claude(&dir, 101, "sess-a");
            let before = json!([{ "folder": "/p", "claude_session_id": "sess-old" },
                                { "folder": "/q", "claude_session_id": "sess-b" }]);
            let file = write(&dir, before.clone());
            // Only the first tab has a shell, and it is in the folder of the second.
            let status = status(vec![session(1, 100, "/q")], None);
            assert_eq!(
                save_ids(&status, &file, &dir, three_trees()),
                Ok(vec!["q".to_owned()])
            );
            assert_eq!(tabs(&file), before);
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_workspaces_file_that_is_a_link_stays_one() {
            let dir = scratch("save-link");
            claude(&dir, 101, "sess-a");
            let real = write(&dir, json!([{ "folder": "/p" }]));
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            assert_eq!(
                save_ids(&status, &link, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(tabs(&real)[0]["claude_session_id"], "sess-a");
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_file_that_cannot_be_read_is_an_error_and_not_all_saved() {
            let dir = scratch("save-no-file");
            let status = status(vec![session(1, 100, "/p")], None);
            assert!(
                save_ids(&status, &dir.join("none.json"), &dir, three_trees())
                    .is_err_and(|why| why.contains("none.json"))
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn save_ids_at_keeps_name_for_auto_title_and_inner_claude() {
            // 1. Auto title on a new conversation keeps the Rusterm name.
            let dir = scratch("save-auto");
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-b","name":"Auto title","nameSource":"auto","startedAt":200}"#,
            )
            .unwrap();
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "sess-a",
                    "session_name": "rusterm:worker",
                    "named_here": true
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            let tab = &tabs(&file)[0];
            assert_eq!(tab["claude_session_id"], "sess-b");
            assert_eq!(tab["session_name"], "rusterm:worker");
            fs::remove_dir_all(&dir).unwrap();

            // 2. Inner claude under another claude keeps both session_name and claude_name,
            //    while still updating claude_session_id (rule 6).
            let dir = scratch("save-inner");
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-outer","name":"outer","startedAt":100}"#,
            )
            .unwrap();
            fs::write(
                dir.join("102.json"),
                r#"{"sessionId":"sess-inner","name":"Inner rename","startedAt":200}"#,
            )
            .unwrap();
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "sess-outer",
                    "session_name": "rusterm:worker",
                    "named_here": true,
                    "claude_name": {"conversation": "sess-outer", "name": "outer"}
                }]),
            );
            let table: Table = Arc::new(|| vec![(100, 1), (101, 100), (102, 101)]);
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            assert_eq!(save_ids(&daemon_status, &file, &dir, table), Ok(Vec::new()));
            let tab = &tabs(&file)[0];
            // #558: outer conversation id is kept while inner claude runs.
            assert_eq!(tab["claude_session_id"], "sess-outer");
            assert_eq!(tab["session_name"], "rusterm:worker");
            assert_eq!(
                tab["claude_name"],
                json!({"conversation": "sess-outer", "name": "outer"})
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn save_ids_at_applies_same_conversation_rename_and_skips_noop_writes() {
            use std::os::unix::fs::MetadataExt;

            let dir = scratch("save-same-conv-rename");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "sess-a",
                    "session_name": "rusterm:worker",
                    "named_here": true,
                    "claude_name": {"conversation": "sess-a"}
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            let ino = |p: &Path| fs::metadata(p).unwrap().ino();

            // 1. Auto title on same conversation is skipped and does NOT rewrite the file.
            let before_ino = ino(&file);
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-a","name":"Auto title","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(ino(&file), before_ino, "skipped auto title must not write");
            assert_eq!(tabs(&file)[0]["session_name"], "rusterm:worker");
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "sess-a"})
            );

            // 2. Real `/rename` to the SAME words in the SAME conversation updates and writes.
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-a","name":"Auto title","nameSource":"user","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            let after_rename_ino = ino(&file);
            assert_ne!(after_rename_ino, before_ino, "real /rename must write");
            assert_eq!(tabs(&file)[0]["session_name"], "Auto title");
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "sess-a", "name": "Auto title"})
            );

            // 3. Repeating the exact same look writes nothing.
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(ino(&file), after_rename_ino, "noop look must not write");
            fs::remove_dir_all(&dir).unwrap();

            // 4. Unnamed tab keeps claude_name with source via save_ids_at (P1):
            //    auto 1 saved -> auto 2 replaces it -> repeating auto 2 writes nothing.
            let dir = scratch("save-unnamed-source");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "sess-a"
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-a","name":"Auto 1","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "Auto 1");
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "sess-a", "name": "Auto 1", "source": "auto"})
            );
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-a","name":"Auto 2","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "Auto 2");
            let auto2_ino = ino(&file);
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(ino(&file), auto2_ino, "repeated auto title must not write");
            fs::remove_dir_all(&dir).unwrap();

            // 5. Older saved tab without named_here or claude_name treats existing name as given:
            //    auto title does not overwrite it and does not write the file.
            let dir = scratch("save-old-file-auto");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "sess-a",
                    "session_name": "typed"
                }]),
            );
            let old_ino = ino(&file);
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-a","name":"Auto title","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "typed");
            assert_eq!(
                ino(&file),
                old_ino,
                "old file with skipped auto must not write"
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn save_ids_at_clears_old_name_for_unnamed_new_conversation_like_window() {
            use std::os::unix::fs::MetadataExt;

            let ino = |p: &Path| fs::metadata(p).unwrap().ino();

            // 1. Unnamed tab (both with and without prior claude_name):
            //    named conversation A -> B without name -> B with auto title.
            for (label, initial_tab) in [
                (
                    "save-switch-to-unnamed-with-seen",
                    json!({
                        "folder": "/p",
                        "claude_session_id": "sess-a",
                        "session_name": "name-a",
                        "claude_name": {"conversation": "sess-a", "name": "name-a"}
                    }),
                ),
                (
                    "save-switch-to-unnamed-no-seen",
                    json!({
                        "folder": "/p",
                        "claude_session_id": "sess-a",
                        "session_name": "name-a"
                    }),
                ),
            ] {
                let dir = scratch(label);
                let file = write(&dir, json!([initial_tab]));
                let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));

                fs::write(
                    dir.join("101.json"),
                    r#"{"sessionId":"sess-b","startedAt":200}"#,
                )
                .unwrap();
                assert_eq!(
                    save_ids(&daemon_status, &file, &dir, three_trees()),
                    Ok(Vec::new())
                );
                let tab = &tabs(&file)[0];
                assert_eq!(tab["claude_session_id"], "sess-b", "{label}");
                assert!(
                    tab.get("session_name").is_none(),
                    "old name must be cleared for {label}: {tab}"
                );
                assert_eq!(
                    tab["claude_name"],
                    json!({"conversation": "sess-b"}),
                    "{label}"
                );

                // Repeating B without a name writes nothing.
                let after_b_none = ino(&file);
                assert_eq!(
                    save_ids(&daemon_status, &file, &dir, three_trees()),
                    Ok(Vec::new())
                );
                assert_eq!(
                    ino(&file),
                    after_b_none,
                    "repeated B without name must not write for {label}"
                );

                // B then gets an automatic title: it is taken (not blocked by A's name).
                fs::write(
                    dir.join("101.json"),
                    r#"{"sessionId":"sess-b","name":"Auto B","nameSource":"auto","startedAt":200}"#,
                )
                .unwrap();
                assert_eq!(
                    save_ids(&daemon_status, &file, &dir, three_trees()),
                    Ok(Vec::new())
                );
                let tab = &tabs(&file)[0];
                assert_eq!(tab["claude_session_id"], "sess-b", "{label}");
                assert_eq!(tab["session_name"], "Auto B", "{label}");
                assert_eq!(
                    tab["claude_name"],
                    json!({"conversation": "sess-b", "name": "Auto B", "source": "auto"}),
                    "{label}"
                );
                let after_b_auto = ino(&file);
                assert_eq!(
                    save_ids(&daemon_status, &file, &dir, three_trees()),
                    Ok(Vec::new())
                );
                assert_eq!(
                    ino(&file),
                    after_b_auto,
                    "repeated Auto B must not write for {label}"
                );

                // Same steps in the window produce the exact same end state.
                let mut s =
                    crate::Session::new("/p", None, crate::Program::Claude, crate::Status::Running);
                s.live = Some(1);
                let mut win = crate::Rusterm::new(vec![crate::Workspace::new("ws", vec![s])]);
                let a_info = info("sess-a", Some("name-a"));
                let b_none = info("sess-b", None);
                let b_auto = ClaudeSessionInfo {
                    auto: true,
                    ..info("sess-b", Some("Auto B"))
                };
                win.session_changed(1, None, None, Some(&a_info), false);
                win.session_changed(1, None, None, Some(&b_none), false);
                let wtab = &win.workspaces[0].sessions[0];
                assert_eq!(wtab.claude_session_id.as_deref(), Some("sess-b"));
                assert_eq!(wtab.session_name, None);
                assert_eq!(
                    serde_json::to_value(&wtab.claude_name).unwrap(),
                    json!({"conversation": "sess-b"})
                );
                win.session_changed(1, None, None, Some(&b_auto), false);
                let wtab = &win.workspaces[0].sessions[0];
                assert_eq!(wtab.claude_session_id.as_deref(), Some("sess-b"));
                assert_eq!(wtab.session_name.as_deref(), Some("Auto B"));
                assert_eq!(
                    serde_json::to_value(&wtab.claude_name).unwrap(),
                    tab["claude_name"]
                );
                fs::remove_dir_all(&dir).unwrap();
            }

            // 2. named_here tab: keeps its name across B without name and B with auto title.
            let dir = scratch("save-named-here-switch-to-unnamed");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "sess-a",
                    "session_name": "rusterm:worker",
                    "named_here": true,
                    "claude_name": {"conversation": "sess-a", "name": "name-a"}
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-b","startedAt":200}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "rusterm:worker");
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "sess-b"})
            );
            let kept_ino = ino(&file);
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-b","name":"Auto B","nameSource":"auto","startedAt":200}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "rusterm:worker");
            assert_eq!(
                ino(&file),
                kept_ino,
                "skipped auto on named_here must not write"
            );
            fs::remove_dir_all(&dir).unwrap();

            // 3. Old file without claude_name, same conversation without name: keeps name, no write.
            let dir = scratch("save-old-file-same-none");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "sess-a",
                    "session_name": "typed"
                }]),
            );
            let old_ino = ino(&file);
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"sess-a","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "typed");
            assert_eq!(
                ino(&file),
                old_ino,
                "old file same conv without name must not write"
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn save_ids_at_keeps_outer_name_when_outer_returns_without_name_after_inner() {
            use std::os::unix::fs::MetadataExt;

            let ino = |p: &Path| fs::metadata(p).unwrap().ino();
            let inner_table: Table = Arc::new(|| vec![(100, 1), (101, 100), (102, 101)]);

            // 1. Outer given name -> inner claude -> outer without name -> outer auto title.
            let dir = scratch("save-outer-given-return-none");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "outer",
                    "session_name": "mine-by-rename",
                    "claude_name": {"conversation": "outer", "name": "mine-by-rename"}
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));

            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"outer","name":"mine-by-rename","startedAt":100}"#,
            )
            .unwrap();
            fs::write(
                dir.join("102.json"),
                r#"{"sessionId":"inner","name":"Inner","startedAt":200}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, Arc::clone(&inner_table)),
                Ok(Vec::new())
            );
            // #558: outer conversation id is kept while inner claude runs.
            assert_eq!(tabs(&file)[0]["claude_session_id"], "outer");
            assert_eq!(tabs(&file)[0]["session_name"], "mine-by-rename");

            // Inner ends; outer momentarily reports no name.
            fs::remove_file(dir.join("102.json")).unwrap();
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"outer","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["claude_session_id"], "outer");
            assert_eq!(
                tabs(&file)[0]["session_name"],
                "mine-by-rename",
                "outer given name must stay when outer returns without a name"
            );
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "outer", "name": "mine-by-rename"})
            );

            // Outer then shows an automatic title: given name stays, no write.
            let after_return = ino(&file);
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"outer","name":"Auto outer","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "mine-by-rename");
            assert_eq!(ino(&file), after_return, "skipped auto must not write");
            fs::remove_dir_all(&dir).unwrap();

            // 2. Outer automatic name -> inner claude -> outer without name -> outer auto 2.
            let dir = scratch("save-outer-auto-return-none");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "outer",
                    "session_name": "Auto 1",
                    "claude_name": {"conversation": "outer", "name": "Auto 1", "source": "auto"}
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));

            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"outer","name":"Auto 1","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            fs::write(
                dir.join("102.json"),
                r#"{"sessionId":"inner","name":"Inner","startedAt":200}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, Arc::clone(&inner_table)),
                Ok(Vec::new())
            );
            // #558: outer conversation id is kept while inner claude runs.
            assert_eq!(tabs(&file)[0]["claude_session_id"], "outer");
            assert_eq!(tabs(&file)[0]["session_name"], "Auto 1");

            fs::remove_file(dir.join("102.json")).unwrap();
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"outer","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["claude_session_id"], "outer");
            assert_eq!(
                tabs(&file)[0]["session_name"],
                "Auto 1",
                "outer auto name must stay when outer returns without a name"
            );
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "outer", "name": "Auto 1", "source": "auto"})
            );

            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"outer","name":"Auto 2","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "Auto 2");
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "outer", "name": "Auto 2", "source": "auto"})
            );
            fs::remove_dir_all(&dir).unwrap();

            // 3. Real switch A -> B (no name) -> A (no name) -> A (auto): clears on B,
            //    stays None on A without name, takes Auto A.
            let dir = scratch("save-a-b-a");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "a",
                    "session_name": "name-a",
                    "claude_name": {"conversation": "a", "name": "name-a"}
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            fs::write(dir.join("101.json"), r#"{"sessionId":"b","startedAt":200}"#).unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert!(tabs(&file)[0].get("session_name").is_none());
            fs::write(dir.join("101.json"), r#"{"sessionId":"a","startedAt":300}"#).unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert!(tabs(&file)[0].get("session_name").is_none());
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"a","name":"Auto A","nameSource":"auto","startedAt":300}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "Auto A");
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn name_owner_table_in_save_ids_at_and_old_tab_inner_claude() {
            use std::os::unix::fs::MetadataExt;

            #[derive(Clone, Copy, Debug)]
            enum SeenKind {
                Absent,
                Same,
                Other,
            }
            #[derive(Clone, Copy, Debug)]
            enum FoundKind {
                None,
                Derived,
                Auto,
                Given,
            }

            let ino = |p: &Path| fs::metadata(p).unwrap().ino();
            let dir = scratch("save-owner-table");
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));

            for seen_kind in [SeenKind::Absent, SeenKind::Same, SeenKind::Other] {
                for held_same in [false, true] {
                    for named_here in [false, true] {
                        for found_kind in [
                            FoundKind::None,
                            FoundKind::Derived,
                            FoundKind::Auto,
                            FoundKind::Given,
                        ] {
                            let expected = match (named_here, seen_kind, held_same, found_kind) {
                                (true, SeenKind::Same, _, FoundKind::Given) => Some("g"),
                                (true, _, _, _) => Some("curr"),
                                (false, SeenKind::Same, _, FoundKind::Given)
                                | (false, SeenKind::Absent, true, FoundKind::Given) => Some("g"),
                                (false, SeenKind::Same, _, _)
                                | (false, SeenKind::Absent, true, _) => Some("curr"),
                                (false, _, _, FoundKind::None) => None,
                                (false, _, _, FoundKind::Derived) => Some("d"),
                                (false, _, _, FoundKind::Auto) => Some("a"),
                                (false, _, _, FoundKind::Given) => Some("g"),
                            };

                            let mut tab = json!({
                                "folder": "/p",
                                "session_name": "curr",
                                "claude_session_id": if held_same { "in" } else { "held" },
                            });
                            if named_here {
                                tab["named_here"] = true.into();
                            }
                            match seen_kind {
                                SeenKind::Absent => {}
                                SeenKind::Same => {
                                    tab["claude_name"] =
                                        json!({"conversation": "in", "name": "old"});
                                }
                                SeenKind::Other => {
                                    tab["claude_name"] =
                                        json!({"conversation": "other", "name": "old-other"});
                                }
                            }
                            let file = write(&dir, json!([tab]));
                            let session_json = match found_kind {
                                FoundKind::None => r#"{"sessionId":"in","startedAt":200}"#,
                                FoundKind::Derived => {
                                    r#"{"sessionId":"in","name":"d","nameSource":"derived","startedAt":200}"#
                                }
                                FoundKind::Auto => {
                                    r#"{"sessionId":"in","name":"a","nameSource":"auto","startedAt":200}"#
                                }
                                FoundKind::Given => {
                                    r#"{"sessionId":"in","name":"g","nameSource":"user","startedAt":200}"#
                                }
                            };
                            fs::write(dir.join("101.json"), session_json).unwrap();
                            assert_eq!(
                                save_ids(&daemon_status, &file, &dir, three_trees()),
                                Ok(Vec::new())
                            );
                            let after = &tabs(&file)[0];
                            assert_eq!(
                                after.get("session_name").and_then(Value::as_str),
                                expected,
                                "save_ids_at cell seen={seen_kind:?} held_same={held_same} named_here={named_here} found={found_kind:?}"
                            );
                            // Repeating the exact same look writes nothing.
                            let stable_ino = ino(&file);
                            assert_eq!(
                                save_ids(&daemon_status, &file, &dir, three_trees()),
                                Ok(Vec::new())
                            );
                            assert_eq!(
                                ino(&file),
                                stable_ino,
                                "repeat must not write for seen={seen_kind:?} held_same={held_same} named_here={named_here} found={found_kind:?}"
                            );
                        }
                    }
                }
            }
            fs::remove_dir_all(&dir).unwrap();

            // Older saved tab with name "name-a" and held id "a" but NO claude_name:
            // when an inner claude "inner" takes the id, the owner "a" is recorded
            // first so "a" keeps its name when it returns without a name.
            let dir = scratch("save-old-tab-inner");
            let file = write(
                &dir,
                json!([{
                    "folder": "/p",
                    "claude_session_id": "a",
                    "session_name": "name-a"
                }]),
            );
            let daemon_status = status(vec![session(1, 100, "/p")], Some(layout(&[("/p", 1)])));
            let inner_table: Table = Arc::new(|| vec![(100, 1), (101, 100), (102, 101)]);
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"a","name":"name-a","startedAt":100}"#,
            )
            .unwrap();
            fs::write(
                dir.join("102.json"),
                r#"{"sessionId":"inner","name":"Inner","startedAt":200}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, Arc::clone(&inner_table)),
                Ok(Vec::new())
            );
            // #558: outer conversation id is kept while inner claude runs.
            assert_eq!(tabs(&file)[0]["claude_session_id"], "a");
            assert_eq!(tabs(&file)[0]["session_name"], "name-a");
            assert_eq!(
                tabs(&file)[0]["claude_name"],
                json!({"conversation": "a", "name": "name-a"})
            );
            let inner_ino = ino(&file);
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, inner_table),
                Ok(Vec::new())
            );
            assert_eq!(ino(&file), inner_ino, "repeated inner must not write");

            fs::remove_file(dir.join("102.json")).unwrap();
            fs::write(dir.join("101.json"), r#"{"sessionId":"a","startedAt":100}"#).unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "name-a");
            fs::write(
                dir.join("101.json"),
                r#"{"sessionId":"a","name":"Auto A","nameSource":"auto","startedAt":100}"#,
            )
            .unwrap();
            assert_eq!(
                save_ids(&daemon_status, &file, &dir, three_trees()),
                Ok(Vec::new())
            );
            assert_eq!(tabs(&file)[0]["session_name"], "name-a");
            fs::remove_dir_all(&dir).unwrap();
        }
    }
}
