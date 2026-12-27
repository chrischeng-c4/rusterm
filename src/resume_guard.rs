//! Whether a conversation may be resumed (docs/rename.md 4.6): it is not while
//! another process may still have it. It asks the code that follows
//! conversations (`claude_session`), and follows none itself.
//!
//! An error, an empty process table or a file that cannot be read is never
//! free.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::claude_session::{
    encode_project_dir, is_valid_session_id, names, opened_session, opens, Doubt, Folder, Living,
    Processes, Transcripts,
};
use crate::profiles::{Binding, DEFAULT};

#[path = "resume_used.rs"]
mod used;

/// A transcript that was written less than this ago is watched before the
/// conversation is resumed.
pub(crate) const RECENT: Duration = Duration::from_secs(60);
/// How long it is watched.
pub(crate) const WATCH: Duration = Duration::from_secs(2);

/// Where the guard looks, and what it asks about processes.
#[derive(Clone)]
pub(crate) struct Places {
    /// The session folder of the default profile.
    pub sessions: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub processes: Arc<dyn Processes>,
}

impl Places {
    /// Those of this user. A test sets its own.
    pub(crate) fn current() -> Self {
        #[cfg(test)]
        {
            test::places()
        }
        #[cfg(not(test))]
        {
            Self {
                sessions: crate::claude_session::default_sessions_dir(),
                home: std::env::var_os("HOME")
                    .filter(|h| !h.is_empty())
                    .map(PathBuf::from),
                processes: Arc::new(crate::claude_session::Live),
            }
        }
    }
}

/// Test seam: nothing here reads the Claude folder or the processes of the
/// user.
#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Processes that the test made up: arguments and folder by pid.
    #[derive(Default)]
    pub(crate) struct Fake(pub Mutex<HashMap<u32, Made>>);

    /// The arguments and the folder of a made-up process.
    pub(crate) type Made = (Vec<String>, Option<PathBuf>);

    impl Processes for Fake {
        fn table(&self) -> Vec<(u32, u32)> {
            let mut table = vec![(1, 0)];
            table.extend(self.0.lock().unwrap().keys().map(|&pid| (pid, 1)));
            table
        }
        fn args(&self, pid: u32) -> Vec<String> {
            let found = self.0.lock().unwrap().get(&pid).map(|p| p.0.clone());
            found.unwrap_or_default()
        }
        fn cwd(&self, pid: u32) -> Option<PathBuf> {
            self.0.lock().unwrap().get(&pid).and_then(|p| p.1.clone())
        }
        /// A process that this Mac does not have fits every file.
        fn start(&self, pid: u32) -> Option<i64> {
            let known = self.0.lock().unwrap().contains_key(&pid);
            known.then(|| crate::claude_session::process_start(pid).unwrap_or(0))
        }
    }

    thread_local! {
        /// The bytes that comparing copies has read on this thread.
        pub(crate) static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    thread_local! {
        /// The times that this thread has waited for writers.
        pub(crate) static WAITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn count(bytes: usize) {
        READ.with(|read| read.set(read.get() + bytes));
    }

    thread_local! {
        static PLACES: RefCell<Option<Places>> = const { RefCell::new(None) };
    }

    pub(crate) fn set_places(places: Option<Places>) {
        PLACES.with(|p| *p.borrow_mut() = places);
    }

    pub(super) fn places() -> Places {
        PLACES
            .with(|p| p.borrow().clone())
            .unwrap_or_else(|| Places {
                sessions: crate::claude_session::test_sessions_dir(),
                home: None,
                processes: Arc::new(Fake::default()),
            })
    }
}

/// The size and the time of each transcript of a chain.
pub(crate) type Stamps = Vec<(PathBuf, u64, SystemTime)>;

/// A conversation that nothing has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Free {
    /// The last session of the chain: the one to resume.
    pub end: String,
    pub chain: Vec<String>,
    /// Set when the chain was written so lately that it has to be watched.
    pub written: Option<Stamps>,
}

/// Why a conversation was not resumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    Held,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Free(Free),
    Held,
    Unknown,
}

/// The processes as they were when it was made, and the folders they may use.
pub(crate) struct Guard {
    /// The session files of each configuration folder.
    folders: Vec<Folder>,
    alive: HashSet<u32>,
    /// The processes that may not be the writers of their session files.
    doubts: HashMap<u32, Doubt>,
    args: HashMap<u32, Vec<String>>,
    processes: Arc<dyn Processes>,
    lookup: Lookup,
    transcripts: Transcripts,
    holders_gone: Option<SystemTime>,
    /// After the answer "held": the background job that has it, and its
    /// configuration folder. `None` is another process.
    pub(crate) job: Option<(String, PathBuf)>,
    /// After the answer "unknown": see [`Self::by_hand`].
    pub(crate) by_hand: Option<String>,
    /// The configuration folder of a custom profile.
    own: Option<PathBuf>,
}

/// Finds the transcripts, and says when that cannot be done.
struct Lookup {
    configs: Vec<PathBuf>,
    /// The project folders of each configuration folder, listed once.
    projects: HashMap<PathBuf, Vec<PathBuf>>,
    /// The transcripts of each session, the longest first.
    found: HashMap<String, Vec<PathBuf>>,
}

thread_local! {
    static TRANSCRIPTS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How often this thread has looked for transcripts or read one, in a build
/// with debug assertions. The thread that draws the window must not once the
/// window is there: a disk can be late.
#[doc(hidden)]
pub fn transcripts_read_by_this_thread() -> usize {
    TRANSCRIPTS_READ.get()
}

fn reads() {
    if cfg!(debug_assertions) {
        TRANSCRIPTS_READ.set(TRANSCRIPTS_READ.get() + 1);
    }
}

impl Lookup {
    fn projects(&mut self, config: &Path) -> io::Result<&[PathBuf]> {
        if !self.projects.contains_key(config) {
            let listed = match fs::read_dir(config.join("projects")) {
                Ok(entries) => entries
                    .map(|entry| entry.map(|entry| entry.path()))
                    .collect::<io::Result<Vec<_>>>()?,
                Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error),
            };
            self.projects.insert(config.to_owned(), listed);
        }
        Ok(&self.projects[config])
    }

    /// The newest transcript of `id` below `config`.
    fn newest(&mut self, config: &Path, id: &str) -> io::Result<Option<PathBuf>> {
        reads();
        let name = format!("{id}.jsonl");
        let mut newest: Option<(SystemTime, PathBuf)> = None;
        for project in self.projects(config)? {
            let path = project.join(&name);
            match fs::metadata(&path) {
                Ok(found) if found.is_file() => {
                    let written = found.modified()?;
                    if newest.as_ref().is_none_or(|(was, _)| written > *was) {
                        newest = Some((written, path));
                    }
                }
                Ok(_) => return Err(io::Error::other("not a regular file")),
                // A project entry may be a plain file.
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(newest.map(|(_, path)| path))
    }

    /// The transcripts of `id` in all folders, the longest first. The others
    /// must be its beginning: a copy that was left behind. Else there are two
    /// conversations of one id, which cannot be told.
    fn all(&mut self, id: &str) -> io::Result<&[PathBuf]> {
        if !self.found.contains_key(id) {
            let mut found = Vec::new();
            for config in self.configs.clone() {
                if let Some(path) = self.newest(&config, id)? {
                    found.push((fs::metadata(&path)?.len(), path));
                }
            }
            found.sort_by_key(|(length, _)| std::cmp::Reverse(*length));
            if let Some(((_, longest), rest)) = found.split_first() {
                for (_, path) in rest {
                    if !is_beginning(path, longest)? {
                        return Err(io::Error::other("two transcripts of one session"));
                    }
                }
            }
            let paths = found.into_iter().map(|(_, path)| path).collect();
            self.found.insert(id.to_owned(), paths);
        }
        Ok(&self.found[id])
    }
}

/// How much of each end of a shorter copy is compared.
const EDGE: u64 = 64 * 1024;

/// Whether the file `short` is how the file `long` begins, as far as its first
/// and last [`EDGE`] bytes say: a transcript can be large, and Claude Code
/// only appends to it, so two that went on apart differ at the end.
fn is_beginning(short: &Path, long: &Path) -> io::Result<bool> {
    let mut short = File::open(short)?;
    let mut long = File::open(long)?;
    let length = short.metadata()?.len();
    if long.metadata()?.len() < length {
        return Ok(false);
    }
    for at in [0, length.saturating_sub(EDGE)] {
        let size = usize::try_from(EDGE.min(length - at)).unwrap_or_default();
        let mut a = vec![0u8; size];
        let mut b = vec![0u8; size];
        short.seek(SeekFrom::Start(at))?;
        long.seek(SeekFrom::Start(at))?;
        short.read_exact(&mut a)?;
        long.read_exact(&mut b)?;
        #[cfg(test)]
        test::count(2 * size);
        if a != b {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The id that `from`, as `--resume` takes it, names. `None` for a name or a
/// search word, which says nothing about the conversation.
fn id_in(from: &str) -> Option<&str> {
    let id = match from.strip_suffix(".jsonl") {
        Some(path) => Path::new(path).file_name()?.to_str()?,
        None => from,
    };
    let uuid = id.len() == 36
        && id.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    uuid.then_some(id)
}

impl Guard {
    pub(crate) fn new(configs: Vec<PathBuf>, processes: Arc<dyn Processes>) -> Self {
        let mut folders: Vec<Folder> = configs
            .iter()
            .map(|config| Folder::load(&config.join("sessions")))
            .collect();
        // After the files: a process that wrote one of them is in the table.
        let alive = processes.table().into_iter().map(|(pid, _)| pid).collect();
        // But the id of a file can have gone to another process in between.
        let mut starts = HashMap::new();
        let mut start = |pid| *starts.entry(pid).or_insert_with(|| processes.start(pid));
        let doubts = folders
            .iter_mut()
            .flat_map(|folder| folder.check_writers(&alive, &mut start))
            .collect();
        Self {
            folders,
            alive,
            doubts,
            ..Self::empty(configs, processes)
        }
    }

    /// The guard of the tabs of the profile `profile`. A custom profile has a
    /// folder of each name, as far as they are there.
    pub(crate) fn of(places: &Places, profile: &str) -> Self {
        Self {
            own: Self::own_folder(places, profile),
            ..Self::new(
                Self::configs(places, profile),
                Arc::clone(&places.processes),
            )
        }
    }

    /// One that follows conversations only, and asks about no process: it
    /// answers [`Self::went_on`].
    pub(crate) fn transcripts_of(places: &Places, profile: &str) -> Self {
        Self {
            own: Self::own_folder(places, profile),
            ..Self::empty(
                Self::configs(places, profile),
                Arc::clone(&places.processes),
            )
        }
    }

    fn own_folder(places: &Places, profile: &str) -> Option<PathBuf> {
        let home = places.home.as_deref().filter(|_| profile != DEFAULT)?;
        let binding = Binding {
            profile_id: profile.to_owned(),
            ..Binding::default()
        };
        Some(binding.config(home))
    }

    fn configs(places: &Places, profile: &str) -> Vec<PathBuf> {
        let default = places.sessions.as_deref().and_then(Path::parent);
        let mut configs: Vec<PathBuf> = default.into_iter().map(Path::to_path_buf).collect();
        if let Some(home) = places.home.as_deref().filter(|_| profile != DEFAULT) {
            let binding = Binding {
                profile_id: profile.to_owned(),
                ..Binding::default()
            };
            configs.extend(binding.folders(home));
        }
        configs
    }

    fn empty(configs: Vec<PathBuf>, processes: Arc<dyn Processes>) -> Self {
        Self {
            folders: Vec::new(),
            alive: HashSet::new(),
            doubts: HashMap::new(),
            args: HashMap::new(),
            processes,
            lookup: Lookup {
                configs,
                projects: HashMap::new(),
                found: HashMap::new(),
            },
            transcripts: Transcripts::default(),
            holders_gone: None,
            job: None,
            by_hand: None,
            own: None,
        }
    }

    /// For the move: the time the recorded holders ended. What is written
    /// after it has another writer.
    pub(crate) fn holders_gone(mut self, at: SystemTime) -> Self {
        self.holders_gone = Some(at);
        self
    }

    /// The chain of `id` over all folders. `parked` as in `moves()`.
    fn chain(&mut self, id: &str, parked: bool) -> Option<Vec<String>> {
        reads();
        let lookup = &mut self.lookup;
        self.transcripts.follow(id, parked, &mut |_, id| {
            lookup.all(id).ok().map(|paths| paths.first().cloned())
        })
    }

    fn args(&mut self, pid: u32) -> Vec<String> {
        let processes = &self.processes;
        self.args
            .entry(pid)
            .or_insert_with(|| processes.args(pid))
            .clone()
    }

    pub(crate) fn ask(&mut self, id: &str) -> Answer {
        self.job = None;
        let answer = self.look(id).unwrap_or(Answer::Unknown);
        if answer == Answer::Unknown {
            self.by_hand = self.by_hand(id);
        }
        answer
    }

    /// The session that the user can resume by hand when the guard does not: the
    /// end of the chain of `id`. `None` when the end cannot be told, as an
    /// older one hides what came after it, and when the folder of the profile
    /// does not have all of it: a `claude` in the tab reads no other folder.
    pub(crate) fn by_hand(&mut self, id: &str) -> Option<String> {
        if !is_valid_session_id(id) {
            return None;
        }
        let end = self.chain(id, true)?.pop()?;
        if let Some(own) = &self.own {
            let longest = self.lookup.all(&end).ok()?.first()?.clone();
            let own = self.lookup.newest(own, &end).ok()??;
            let length = |path: &Path| fs::metadata(path).map(|found| found.len()).ok();
            if length(&own)? < length(&longest)? {
                return None;
            }
        }
        Some(end)
    }

    /// `None` when it cannot be told.
    fn look(&mut self, id: &str) -> Option<Answer> {
        if !is_valid_session_id(id) || self.alive.is_empty() {
            return None;
        }
        let mut living: Vec<(usize, Living)> = Vec::new();
        for (at, folder) in self.folders.iter().enumerate() {
            living.extend(folder.living(&self.alive)?.into_iter().map(|l| (at, l)));
        }
        let chain = self.chain(id, true)?;
        let in_chain = |from: &str| chain.iter().any(|id| names(from, id));
        // The terminal that sent it to the background can still be open. The job
        // is named then: it has the conversation, and it can be attached.
        let mut held = false;
        for (at, process) in &living {
            // An older version may write no id: then it is not said which.
            let job = process.job.clone().unwrap_or_default();
            let job = process
                .background
                .then(|| (job, self.lookup.configs[*at].clone()));
            // A job that was started from the chain counts, and a conversation
            // that went on from a process to the asked one.
            let has = chain.contains(&process.id)
                || process.background
                    && opened_session(&self.args(process.pid)).is_some_and(|from| in_chain(&from))
                || self
                    .chain(&process.id, false)
                    .is_some_and(|own| own.iter().any(|other| other == id));
            if has {
                held = true;
                self.job = job.or_else(|| self.job.take());
            }
        }
        if held {
            return Some(Answer::Held);
        }
        // A process without a session file: attached, or only just started. And
        // one that may not be the writer of its file.
        let not_known = |pid: &u32| self.doubts.get(pid) == Some(&Doubt::NotKnown);
        let without: Vec<u32> = self
            .alive
            .iter()
            .copied()
            .filter(|pid| not_known(pid) || living.iter().all(|(_, l)| l.pid != *pid))
            .collect();
        let mut attached = Vec::new();
        // A Claude of this project whose conversation cannot be told.
        let mut unsure = Vec::new();
        for pid in without {
            let args = self.args(pid);
            let doubt = self.doubts.get(&pid).copied();
            if args.is_empty() && doubt.is_some() && self.lives(pid) {
                unsure.push(pid);
            }
            if !opens(&args) {
                continue;
            }
            let from = opened_session(&args);
            if from.as_deref().is_some_and(in_chain) {
                return Some(Answer::Held);
            }
            // What it opens is known: it holds that and what came of it.
            match from
                .as_deref()
                .and_then(id_in)
                .and_then(|opened| self.chain(opened, true))
            {
                Some(own) if own.iter().any(|id| chain.contains(id)) => return Some(Answer::Held),
                Some(_) => {}
                // Its file could stand for it here, and may not be its own.
                None if doubt == Some(Doubt::NotKnown) => unsure.push(pid),
                None => attached.push(pid),
            }
        }
        for (at, process) in &living {
            if !process.background && !process.headless && self.is_unsure(&[*at], process.pid) {
                unsure.push(process.pid);
            }
        }
        let all: Vec<usize> = (0..self.folders.len()).collect();
        for pid in attached {
            if self.is_unsure(&all, pid) {
                unsure.push(pid);
            }
        }
        let stamps = self.stamps(&chain)?;
        let projects: HashSet<&str> = stamps
            .iter()
            .filter_map(|(path, ..)| path.parent()?.file_name()?.to_str())
            .collect();
        let here = |pid| {
            self.processes
                .cwd(pid)
                .is_none_or(|cwd| projects.contains(encode_project_dir(&cwd).as_str()))
        };
        if unsure.into_iter().any(here) {
            return None;
        }
        let now = SystemTime::now();
        if stamps.iter().any(|(.., written)| *written > now) {
            return None;
        }
        let recent = stamps
            .iter()
            .any(|(.., written)| now.duration_since(*written).is_ok_and(|age| age < RECENT));
        let written = match self.holders_gone {
            Some(gone) if stamps.iter().any(|(.., written)| *written > gone) => return None,
            Some(_) => None,
            None => recent.then_some(stamps),
        };
        Some(Answer::Free(Free {
            end: chain.last()?.clone(),
            chain,
            written,
        }))
    }

    /// Whether a background job of Claude Code has the conversation `id`.
    pub(crate) fn runs_in_background(&mut self, id: &str) -> bool {
        if !is_valid_session_id(id) {
            return false;
        }
        let mut jobs = Vec::new();
        for folder in &self.folders {
            let living = folder.living(&self.alive).unwrap_or_default();
            jobs.extend(living.into_iter().filter(|process| process.background));
        }
        let chain = self.chain(id, true).unwrap_or_else(|| vec![id.to_owned()]);
        jobs.iter().any(|job| {
            chain.contains(&job.id)
                || opened_session(&self.args(job.pid))
                    .is_some_and(|from| chain.iter().any(|id| names(&from, id)))
                || self
                    .chain(&job.id, false)
                    .is_some_and(|own| own.iter().any(|other| other == id))
        })
    }

    /// Whether the process still answers. One that has ended says nothing.
    fn lives(&self, pid: u32) -> bool {
        self.processes.start(pid).is_some() || self.processes.cwd(pid).is_some()
    }

    /// Whether `pid` is unsure in each of the folders `at`.
    fn is_unsure(&mut self, at: &[usize], pid: u32) -> bool {
        let args = self.args(pid);
        !at.is_empty()
            && at
                .iter()
                .all(|&at| self.folders[at].unsure(pid, &|_| args.clone(), &mut self.transcripts))
    }

    fn stamps(&mut self, chain: &[String]) -> Option<Stamps> {
        let mut stamps = Vec::new();
        for id in chain {
            for path in self.lookup.all(id).ok()? {
                let found = fs::metadata(path).ok()?;
                stamps.push((path.clone(), found.len(), found.modified().ok()?));
            }
        }
        Some(stamps)
    }

    /// The second look at a chain that was written lately, by a new guard:
    /// free only when it is as it was.
    pub(crate) fn confirm(&mut self, id: &str, before: &Free) -> Answer {
        match self.ask(id) {
            Answer::Free(free)
                if free.chain == before.chain && self.stamps(&free.chain) == before.written =>
            {
                Answer::Free(free)
            }
            Answer::Held => Answer::Held,
            // Also when it was free and has changed.
            _ => {
                self.by_hand = self.by_hand(id);
                Answer::Unknown
            }
        }
    }

    /// When the conversation `id` was used last (#376): the time of its last
    /// prompt or answer, from the end of its chain on. Without one, when the
    /// end of the chain was written.
    pub(crate) fn last_used(&mut self, id: &str) -> Option<SystemTime> {
        let chain = self.chain(id, false)?;
        let mut budget = used::Budget::new();
        for part in chain.iter().rev() {
            let Some(path) = self.lookup.all(part).ok().and_then(|all| all.first()) else {
                continue;
            };
            if let Some(at) = used::last_said(path, &mut budget) {
                return Some(at);
            }
        }
        let path = self.lookup.all(chain.last()?).ok()?.first()?;
        fs::metadata(path).ok()?.modified().ok()
    }

    /// The session in which the conversation `id` is now. `None` when that
    /// cannot be told.
    pub(crate) fn end_of(&mut self, id: &str) -> Option<String> {
        is_valid_session_id(id)
            .then(|| self.chain(id, true))??
            .pop()
    }

    /// The sessions in which the conversation `id` went on, itself first. Only
    /// itself when that cannot be told.
    pub(crate) fn went_on(&mut self, id: &str) -> Vec<String> {
        self.chain(id, false).unwrap_or_else(|| vec![id.to_owned()])
    }

    /// Copies into `config` what another folder has more of (4.9).
    pub(crate) fn bring(&mut self, config: &Path, chain: &[String]) -> io::Result<()> {
        for id in chain {
            let Some(longest) = self.lookup.all(id)?.first().cloned() else {
                continue;
            };
            let target = match self.lookup.newest(config, id)? {
                Some(own) if fs::metadata(&own)?.len() >= fs::metadata(&longest)?.len() => continue,
                Some(own) => own,
                None => {
                    let project = longest.parent().and_then(Path::file_name);
                    let project = project.ok_or_else(|| io::Error::other("no project"))?;
                    let name = format!("{id}.jsonl");
                    config.join("projects").join(project).join(name)
                }
            };
            if let Some(folder) = target.parent() {
                fs::create_dir_all(folder)?;
            }
            let part = target.with_extension("jsonl.part");
            fs::copy(&longest, &part)?;
            fs::rename(&part, &target)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "resume_guard_reuse_tests.rs"]
mod reuse_tests;

#[cfg(test)]
#[path = "resume_used_tests.rs"]
mod used_tests;

#[cfg(test)]
#[path = "resume_waiting_tests.rs"]
mod waiting_tests;

#[cfg(test)]
#[path = "resume_guard_tests.rs"]
pub(crate) mod tests;
