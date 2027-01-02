//! Zero-subprocess detection of the Claude Code session running under a tab's
//! shell process tree.
//!
//! Claude Code records its active session metadata in
//! `$HOME/.claude/sessions/<pid>.json` as `{"sessionId": "<id>", ...}`. We walk
//! the macOS process tree rooted at the tab's shell PID, from one `sysctl` for
//! all processes, and read any matching `<pid>.json` without spawning
//! subprocesses.
//!
//! Which conversation is the tab's was checked with Claude Code 2.1.353, on
//! fields and records that are not documented:
//! - `←` moves a conversation to a job of the background service. The
//!   transcript of the terminal then ends with a `continued-in` record that
//!   names the job's session, and the file of the terminal gets `parkedJobId`,
//!   which the job's file has as `jobId`.
//! - The field stays when the terminal gets another conversation by `/clear` or
//!   `/resume`, so the record decides: it counts while no `user` or `assistant`
//!   line follows it.
//! - A job made by a move is started with `--resume` and the id it came from.
//!   Such a job and no record at all is taken for a record of another form.
//! - `claude attach`, and `claude --resume` of a running job, write no file.
//! - The service is one process for all jobs, under whichever tab started it.
//!   It and its jobs lead their own process groups, so closing a tab or
//!   stopping `rustermd`, which signal groups of the terminal, leaves them.
//! - `claude -p` writes a file with an `entrypoint` of `sdk-cli`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_int;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::mem::{size_of, zeroed};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use std::time::{Duration, SystemTime};

use serde_json::Value;

const MAX_SESSION_ID_LEN: usize = 128;
const PROC_ALL_PIDS: u32 = 1;
/// Claude's session files are well under this.
const SESSION_FILE_LIMIT: u64 = 1 << 20;
/// How far from its end a transcript is read for where the conversation is.
const MOVE_FIRST_BYTES: u64 = 64 * 1024;
const MOVE_LIMIT_BYTES: u64 = 4 << 20;
/// A conversation that moved more often than this is not followed.
const MAX_MOVES: usize = 8;
/// The type of the record of a move.
const MOVE: &str = "continued-in";

/// Where a Claude Code session name came from (`docs/pane-names.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NameSource {
    /// Nobody gave the name: Claude Code made it from the folder (`"derived"`).
    Derived,
    /// Claude Code wrote an automatic title (`"auto"`).
    Auto,
    /// Given by the user (`"user"`), or missing/unknown (treated as given).
    #[default]
    Given,
}

impl NameSource {
    pub(crate) fn is_given(&self) -> bool {
        *self == Self::Given
    }
}

/// Active Claude Code session metadata parsed from `$HOME/.claude/sessions/<pid>.json`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClaudeSessionInfo {
    pub id: String,
    pub name: Option<String>,
    /// Nobody gave `name`: Claude Code made it from the folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub derived: bool,
    /// Claude Code wrote `name` as an automatic title (`"nameSource": "auto"`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    /// Another agent runs between this `claude` and the shell of the tab, or
    /// the way up to the shell could not be read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inner: bool,
    /// What the terminal's process was told to resume, when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed: Option<String>,
}

impl ClaudeSessionInfo {
    pub(crate) fn name_source(&self) -> NameSource {
        if self.derived {
            NameSource::Derived
        } else if self.auto {
            NameSource::Auto
        } else {
            NameSource::Given
        }
    }
}

/// What is asked about live processes.
pub(crate) trait Processes: Send + Sync {
    /// The `(pid, ppid)` pairs. Empty when they were not read.
    fn table(&self) -> Vec<(u32, u32)>;
    fn args(&self, pid: u32) -> Vec<String>;
    fn cwd(&self, pid: u32) -> Option<PathBuf>;
    /// When it started, in seconds since 1970. `None` when that is not known.
    fn start(&self, pid: u32) -> Option<i64>;
}

/// Validates that `id` is a safe Claude Code session identifier:
/// non-empty, at most 128 bytes, containing only ASCII alphanumeric characters,
/// `'-'`, or `'_'` (preventing any shell metacharacter injection when written
/// to a tab's PTY as `claude --resume <id>`).
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
thread_local! {
    static TEST_SESSIONS_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Test seam: replaces the default Claude sessions folder for this thread.
#[cfg(test)]
pub(crate) fn set_test_sessions_dir(dir: Option<PathBuf>) {
    TEST_SESSIONS_DIR.with(|d| *d.borrow_mut() = dir);
}

/// The folder that a test of this thread set.
#[cfg(test)]
pub(crate) fn test_sessions_dir() -> Option<PathBuf> {
    TEST_SESSIONS_DIR.with(|d| d.borrow().clone())
}

#[cfg(test)]
thread_local! {
    static TEST_PROCESS_NAMES: std::cell::RefCell<Option<HashMap<u32, Vec<u8>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test seam: replaces process-name lookups for this thread.
#[cfg(test)]
pub(crate) fn set_test_process_names(names: Option<HashMap<u32, Vec<u8>>>) {
    TEST_PROCESS_NAMES.with(|m| *m.borrow_mut() = names);
}

/// The processes of this Mac.
#[cfg_attr(test, allow(dead_code))]
pub(crate) struct Live;

impl Processes for Live {
    fn table(&self) -> Vec<(u32, u32)> {
        list_pid_ppid()
    }
    fn args(&self, pid: u32) -> Vec<String> {
        process_args(pid)
    }
    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        crate::folder::of_process(pid)
    }
    fn start(&self, pid: u32) -> Option<i64> {
        starts_of(process_start)(pid)
    }
}

/// How often this thread did what should be done seldom.
#[cfg(test)]
pub(crate) mod counted {
    use std::cell::Cell;

    thread_local! {
        /// Session files opened and read.
        pub(crate) static READS: Cell<usize> = const { Cell::new(0) };
        /// Maps from a process to its children built.
        pub(crate) static MAPS: Cell<usize> = const { Cell::new(0) };
        /// Tables of all processes of this Mac read.
        pub(crate) static TABLES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn add(what: &'static std::thread::LocalKey<Cell<usize>>) {
        what.with(|n| n.set(n.get() + 1));
    }
}

/// Default Claude Code sessions metadata directory (`$HOME/.claude/sessions`).
pub fn default_sessions_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        if let Some(dir) = TEST_SESSIONS_DIR.with(|d| d.borrow().clone()) {
            return Some(dir);
        }
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".claude/sessions"))
}

/// Detects the active Claude Code session running in `shell_pid` or any of
/// its live descendant processes using the default `$HOME/.claude/sessions`
/// directory.
pub fn for_process_tree(shell_pid: u32) -> Option<ClaudeSessionInfo> {
    let sessions_dir = default_sessions_dir()?;
    for_process_tree_in(shell_pid, &sessions_dir)
}

/// Detects the active Claude Code session running in `shell_pid` or any of
/// its live descendant processes using `sessions_dir`. For a reader of the
/// transcript: where the conversation of the terminal cannot be told, it is
/// the one the terminal had before it was moved.
pub fn for_process_tree_in(shell_pid: u32, sessions_dir: &Path) -> Option<ClaudeSessionInfo> {
    if shell_pid == 0 {
        return None;
    }
    let folder = Folder::load(sessions_dir);
    if folder.files.is_empty() {
        return None;
    }
    shown_under(&folder, shell_pid, &list_pid_ppid())
}

/// The process under `shell_pid`, or that itself, whose session file in
/// `sessions_dir` names the tab's own conversation `id`.
pub(crate) fn pid_of_session(shell_pid: u32, sessions_dir: &Path, id: &str) -> Option<u32> {
    if shell_pid == 0 {
        return None;
    }
    let folder = Folder::load(sessions_dir);
    if folder.is_empty() {
        return None;
    }
    let table = list_pid_ppid();
    let children = Children::of(&table);
    let tree = children.under(shell_pid);
    pid_of_session_in_table(
        &folder,
        shell_pid,
        &children,
        &tree,
        &process_args,
        &process_name,
        id,
    )
}

fn pid_of_session_in_table(
    folder: &Folder,
    shell_pid: u32,
    children: &Children,
    tree: &[u32],
    args: &dyn Fn(u32) -> Vec<String>,
    names: &dyn Fn(u32) -> Option<Vec<u8>>,
    id: &str,
) -> Option<u32> {
    let wrote = |pid, file: &SessionFile| folder.wrote(pid, file);
    let (detection, pid, _) = detect_if_with_pid(
        folder,
        tree,
        args,
        &mut Transcripts::default(),
        &wrote,
        Some((shell_pid, children, names, OnUnknown::Keep)),
    );
    match (detection, pid) {
        (Detection::Found(info), Some(pid)) if info.id == id => Some(pid),
        _ => None,
    }
}

/// [`for_process_tree_in`] with the session files and a process table that was
/// read after them.
fn shown_under(folder: &Folder, shell_pid: u32, table: &[(u32, u32)]) -> Option<ClaudeSessionInfo> {
    let children = Children::of(table);
    let tree = children.under(shell_pid);
    match detect_in_table(
        folder,
        shell_pid,
        &children,
        &tree,
        &process_args,
        &process_name,
        OnUnknown::Keep,
        &mut Transcripts::default(),
    )
    .0
    {
        Detection::Found(info) => Some(info),
        Detection::Unsure(before) => before,
        _ => None,
    }
}

/// What one process walk found under one shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Detection {
    /// The conversation that the terminal of the shell shows.
    Found(ClaudeSessionInfo),
    /// No Claude Code session runs under the shell.
    Gone,
    /// A session file of the shell's tree exists but cannot be read, or the
    /// process that has its id now cannot be shown to be the one that wrote it,
    /// so nothing is known: whatever was known before still holds.
    Unknown,
    /// Claude runs in the terminal, and its conversation is elsewhere and
    /// cannot be told. It has the one the terminal had before, if any.
    Unsure(Option<ClaudeSessionInfo>),
    /// Only programs run by another, such as `claude -p`: their ids. None of
    /// them is the conversation of the tab.
    Helpers(Vec<String>),
}

/// Detects the session under each shell in `shell_pids` with one process
/// walk: `table` lists the `(pid, ppid)` pairs and is called at most once.
/// Without any session file in `sessions_dir` no walk happens and every shell
/// is `Gone`. `None` when the table is empty, which means it was not read.
#[cfg(test)]
pub(crate) fn detect_trees_with(
    shell_pids: &[u32],
    sessions_dir: &Path,
    table: impl FnOnce() -> Vec<(u32, u32)>,
) -> Option<Vec<Detection>> {
    let folder = Folder::load(sessions_dir);
    let children = if folder.is_empty() {
        Children::default()
    } else {
        Children::of(&table())
    };
    let names =
        |pid: u32| process_name(pid).or_else(|| shell_pids.contains(&pid).then(|| b"zsh".to_vec()));
    detect_trees_with_lookup(
        shell_pids,
        &folder,
        &children,
        process_args,
        names,
        &mut Transcripts::default(),
    )
}

/// [`detect_trees`] with a process table that is read only when it is needed.
#[cfg(test)]
pub(crate) fn detect_trees_in(
    shell_pids: &[u32],
    folder: &Folder,
    table: impl FnOnce() -> Vec<(u32, u32)>,
    args: impl Fn(u32) -> Vec<String>,
    transcripts: &mut Transcripts,
) -> Option<Vec<Detection>> {
    let children = if folder.is_empty() {
        Children::default()
    } else {
        Children::of(&table())
    };
    detect_trees(shell_pids, folder, &children, args, transcripts)
}

/// [`detect_trees_in`] with a test-provided process-name lookup.
#[cfg(test)]
pub(crate) fn detect_trees_with_names(
    shell_pids: &[u32],
    folder: &Folder,
    table: impl FnOnce() -> Vec<(u32, u32)>,
    args: impl Fn(u32) -> Vec<String>,
    names: impl Fn(u32) -> Option<Vec<u8>>,
    transcripts: &mut Transcripts,
) -> Option<Vec<Detection>> {
    let children = if folder.is_empty() {
        Children::default()
    } else {
        Children::of(&table())
    };
    detect_trees_with_lookup(shell_pids, folder, &children, args, names, transcripts)
}

/// Detects the session under each shell in `shell_pids`: `children` are those
/// of every process, and `args` gives the arguments of a process. Without any
/// session file `children` is not looked at and every shell is `Gone`. `None`
/// when the process table was not read.
pub(crate) fn detect_trees(
    shell_pids: &[u32],
    folder: &Folder,
    children: &Children,
    args: impl Fn(u32) -> Vec<String>,
    transcripts: &mut Transcripts,
) -> Option<Vec<Detection>> {
    detect_trees_with_lookup(
        shell_pids,
        folder,
        children,
        args,
        process_name,
        transcripts,
    )
}

/// Like [`detect_trees`], for the one-shot move from the old app: when
/// nothing says a `claude` was started by another agent (unreadable ancestry
/// or arguments), takes the conversation it finds instead of returning
/// `Detection::Unknown`; only a `claude` that is surely inner is skipped.
pub(crate) fn detect_trees_for_move(
    shell_pids: &[u32],
    folder: &Folder,
    children: &Children,
    args: impl Fn(u32) -> Vec<String>,
    transcripts: &mut Transcripts,
) -> Option<Vec<Detection>> {
    detect_trees_with_lookup_scan(
        shell_pids,
        folder,
        children,
        args,
        process_name,
        OnUnknown::Take,
        transcripts,
    )
    .map(|found| found.into_iter().map(|(det, _)| det).collect())
}

/// What kind of unknown-ancestry result a scan saw for one tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScanUnknown {
    /// Not an unknown-ancestry result (either decided, or another `NotNow`
    /// reason such as a missing transcript, unsure move, unreadable file, or
    /// raced process that must be tried again on every pass).
    None,
    /// Unknown ancestry that stays so until a process, file, or output changes.
    StableAncestry,
    /// Unknown ancestry that may pass (allowed one early retry before remembering).
    TransientAncestry,
}

/// Like [`detect_trees`], also reporting whether an `Unknown` result comes
/// from unreadable ancestry (stable or transient) rather than another `NotNow`
/// reason.
#[cfg(not(test))]
pub(crate) fn detect_trees_for_scan(
    shell_pids: &[u32],
    folder: &Folder,
    children: &Children,
    args: impl Fn(u32) -> Vec<String>,
    transcripts: &mut Transcripts,
) -> Option<Vec<(Detection, ScanUnknown)>> {
    detect_trees_with_lookup_scan(
        shell_pids,
        folder,
        children,
        args,
        process_name,
        OnUnknown::Keep,
        transcripts,
    )
}

#[cfg(test)]
pub(crate) fn detect_trees_for_scan_with_names(
    shell_pids: &[u32],
    folder: &Folder,
    children: &Children,
    args: impl Fn(u32) -> Vec<String>,
    names: impl Fn(u32) -> Option<Vec<u8>>,
    transcripts: &mut Transcripts,
) -> Option<Vec<(Detection, ScanUnknown)>> {
    detect_trees_with_lookup_scan(
        shell_pids,
        folder,
        children,
        args,
        names,
        OnUnknown::Keep,
        transcripts,
    )
}

fn detect_trees_with_lookup(
    shell_pids: &[u32],
    folder: &Folder,
    children: &Children,
    args: impl Fn(u32) -> Vec<String>,
    names: impl Fn(u32) -> Option<Vec<u8>>,
    transcripts: &mut Transcripts,
) -> Option<Vec<Detection>> {
    detect_trees_with_lookup_scan(
        shell_pids,
        folder,
        children,
        args,
        names,
        OnUnknown::Keep,
        transcripts,
    )
    .map(|found| found.into_iter().map(|(det, _)| det).collect())
}

fn detect_trees_with_lookup_scan(
    shell_pids: &[u32],
    folder: &Folder,
    children: &Children,
    args: impl Fn(u32) -> Vec<String>,
    names: impl Fn(u32) -> Option<Vec<u8>>,
    on_unknown: OnUnknown,
    transcripts: &mut Transcripts,
) -> Option<Vec<(Detection, ScanUnknown)>> {
    let nothing = folder.is_empty();
    if !nothing && !children.read {
        return None;
    }
    Some(
        shell_pids
            .iter()
            .map(|&shell| {
                if shell == 0 || folder.unreadable {
                    (Detection::Unknown, ScanUnknown::None)
                } else if nothing {
                    (Detection::Gone, ScanUnknown::None)
                } else {
                    detect_in_table(
                        folder,
                        shell,
                        children,
                        &children.under(shell),
                        &args,
                        &names,
                        on_unknown,
                        transcripts,
                    )
                }
            })
            .collect(),
    )
}

/// The children of every process, for all shells of a look.
#[derive(Default)]
pub(crate) struct Children {
    /// Sorted.
    of: HashMap<u32, Vec<u32>>,
    /// Parent of each process, for walking up to the shell only when an
    /// interactive Claude is found.
    parent: HashMap<u32, u32>,
    /// The table had a process in it.
    read: bool,
}

impl Children {
    pub(crate) fn of(edges: &[(u32, u32)]) -> Self {
        #[cfg(test)]
        counted::add(&counted::MAPS);
        let mut of: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut parent: HashMap<u32, u32> = HashMap::new();
        for &(pid, ppid) in edges {
            if pid > 0 && ppid > 0 && pid != ppid {
                of.entry(ppid).or_default().push(pid);
                parent.insert(pid, ppid);
            }
        }
        for kids in of.values_mut() {
            kids.sort_unstable();
        }
        Self {
            of,
            parent,
            read: !edges.is_empty(),
        }
    }

    /// Whether the process table was read.
    pub(crate) fn is_read(&self) -> bool {
        self.read
    }

    /// The ancestors of `pid` up to and including `shell`, nearest parent first.
    /// Returns `Some(Vec::new())` when `pid == shell` (the tab's own root process).
    /// Returns `None` if `shell` cannot be reached (missing parent or cycle).
    pub(crate) fn ancestors_up_to(&self, shell: u32, pid: u32) -> Option<Vec<u32>> {
        if shell == 0 || pid == 0 {
            return None;
        }
        if pid == shell {
            return Some(Vec::new());
        }
        let mut path = Vec::new();
        let mut visited = HashSet::from([pid]);
        let mut current = pid;
        while let Some(&ppid) = self.parent.get(&current) {
            if !visited.insert(ppid) {
                return None;
            }
            path.push(ppid);
            if ppid == shell {
                return Some(path);
            }
            current = ppid;
        }
        None
    }

    /// `[root, children..., grandchildren...]` without duplicates.
    fn under(&self, root: u32) -> Vec<u32> {
        if root == 0 {
            return Vec::new();
        }
        let mut order = Vec::new();
        let mut visited = HashSet::from([root]);
        let mut queue = VecDeque::from([root]);
        while let Some(pid) = queue.pop_front() {
            order.push(pid);
            for &kid in self.of.get(&pid).into_iter().flatten() {
                if visited.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
        order
    }
}

/// What is kept of the session files from one pass to the next, by folder and
/// process.
#[derive(Default)]
pub(crate) struct Files(HashMap<PathBuf, HashMap<u32, Kept>>);

struct Kept {
    version: FileVersion,
    /// `None` is a file that is no JSON.
    json: Option<Arc<Value>>,
}

/// Says that a file is still the same one, with the same text.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileVersion {
    place: (u64, u64),
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileVersion {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            place: (metadata.dev(), metadata.ino()),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// A file that was written so lately can be written again with the same time.
const SETTLED: Duration = Duration::from_secs(2);

/// The session files of one folder, each read once at most.
pub(crate) struct Folder {
    projects: PathBuf,
    files: HashMap<u32, Result<Option<SessionFile>, ()>>,
    /// The folder is there and cannot be listed: nothing is known.
    unreadable: bool,
    /// What is asked about the start of a process once the table is read.
    starts: Starts,
}

/// When the process with an id started, in seconds since 1970. `None` when it
/// cannot be asked.
pub(crate) type Starts = Arc<dyn Fn(u32) -> Option<i64> + Send + Sync>;

/// Asks the processes of this Mac.
#[cfg(not(test))]
pub(crate) fn starts() -> Starts {
    starts_of(process_start)
}

/// Asks `ask` for the start of a process. The system says 0 when it does not
/// tell it.
fn starts_of(ask: fn(u32) -> Option<i64>) -> Starts {
    Arc::new(move |pid| ask(pid).filter(|&start| start > 0))
}

/// The tables of tests name processes that this Mac does not have: nothing is
/// said against these, unless a test does.
#[cfg(test)]
pub(crate) fn starts() -> Starts {
    let ask = starts_of(process_start);
    Arc::new(move |pid| ask(pid).or(Some(0)))
}

impl Folder {
    pub(crate) fn load(sessions_dir: &Path) -> Self {
        Self::load_with(sessions_dir, &mut Files::default())
    }

    /// As [`Self::load`], without reading a file again that did not change.
    pub(crate) fn load_with(sessions_dir: &Path, files: &mut Files) -> Self {
        let (pids, unreadable) = session_file_pids(sessions_dir);
        // Those that are gone are not kept.
        let mut before = files.0.remove(sessions_dir).unwrap_or_default();
        let mut kept = HashMap::new();
        let mut read = |pid| {
            let path = sessions_dir.join(format!("{pid}.json"));
            let json = session_json(&path, before.remove(&pid)).map(|(json, version)| {
                if let Some(version) = version {
                    let json = json.clone();
                    kept.insert(pid, Kept { version, json });
                }
                json
            });
            session_file(&path, pid, json)
        };
        let folder = Self {
            projects: sessions_dir
                .parent()
                .unwrap_or(sessions_dir)
                .join("projects"),
            files: pids.into_iter().map(|pid| (pid, read(pid))).collect(),
            unreadable,
            starts: starts(),
        };
        files.0.insert(sessions_dir.to_owned(), kept);
        folder
    }

    /// This folder, with another way to ask for the start of a process.
    pub(crate) fn asking(mut self, starts: &Starts) -> Self {
        self.starts = Arc::clone(starts);
        self
    }

    /// Whether there is no session file.
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The processes that have a session file here.
    pub(crate) fn pids(&self) -> impl Iterator<Item = u32> + '_ {
        self.files.keys().copied()
    }

    /// Whether the folder is there and cannot be listed.
    pub(crate) fn is_unreadable(&self) -> bool {
        self.unreadable
    }

    /// Whether there is a session file with this pid that is not of a job of the
    /// background service. It can be one that cannot be read, or an old one.
    pub(crate) fn has_terminal(&self, pid: u32) -> bool {
        let file = self.files.get(&pid);
        file.is_some_and(|file| !matches!(file, Ok(Some(file)) if file.background))
    }

    /// Whether the job `job` was started with `--resume` of the session `id`.
    fn resumed_from(&self, job: &str, id: &str, args: &dyn Fn(u32) -> Vec<String>) -> bool {
        self.files.iter().any(|(&pid, file)| {
            matches!(file, Ok(Some(file)) if file.background && file.job.as_deref() == Some(job))
                && resumed(&args(pid)).is_some_and(|from| names(&from, id))
        })
    }

    /// The session files of the processes in `alive`, without the spares.
    /// `None` when the folder, or one of these files, cannot be read.
    pub(crate) fn living(&self, alive: &HashSet<u32>) -> Option<Vec<Living>> {
        if self.unreadable {
            return None;
        }
        let mut found = Vec::new();
        for (&pid, file) in self.files.iter().filter(|(pid, _)| alive.contains(pid)) {
            match file {
                Err(()) => return None,
                Ok(Some(file)) if !file.spare => found.push(Living {
                    pid,
                    id: file.info.id.clone(),
                    background: file.background,
                    headless: file.headless,
                    job: file.job.clone(),
                }),
                Ok(_) => {}
            }
        }
        Some(found)
    }

    /// Whether the process that has `pid` now can be the one that wrote `file`.
    /// The id can have been free when the file was read, or since the table was.
    fn wrote(&self, pid: u32, file: &SessionFile) -> bool {
        (self.starts)(pid).and_then(|start| file.fits(start)) == Some(true)
    }

    /// Asks each process in `alive` that has a file here when it started, after
    /// the process table was read. A file that another process wrote is taken
    /// for absent from now on. Returns the processes that have not been shown
    /// to be the writers of their files.
    pub(crate) fn check_writers(
        &mut self,
        alive: &HashSet<u32>,
        start: &mut dyn FnMut(u32) -> Option<i64>,
    ) -> Vec<(u32, Doubt)> {
        let mut doubts = Vec::new();
        self.files.retain(|&pid, file| {
            let Ok(Some(file)) = file else { return true };
            if !alive.contains(&pid) {
                return true;
            }
            let doubt = match start(pid).and_then(|start| file.fits(start)) {
                Some(true) => return true,
                Some(false) => Doubt::Another,
                None => Doubt::NotKnown,
            };
            doubts.push((pid, doubt));
            doubt == Doubt::NotKnown
        });
        doubts
    }

    /// Whether the terminal of `pid` shows a conversation that cannot be told.
    pub(crate) fn unsure(
        &self,
        pid: u32,
        args: &dyn Fn(u32) -> Vec<String>,
        transcripts: &mut Transcripts,
    ) -> bool {
        matches!(
            detect(self, &[pid], args, transcripts),
            Detection::Unsure(_)
        )
    }

    /// The background jobs.
    fn jobs(&self) -> impl Iterator<Item = &SessionFile> {
        self.files
            .values()
            .filter_map(|file| file.as_ref().ok()?.as_ref())
            .filter(|file| file.background && !file.spare)
    }
}

/// Why the process that has an id now may not be the writer of its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Doubt {
    /// It started at another time.
    Another,
    /// Its start is not known.
    NotKnown,
}

/// Whether `from`, as `--resume` takes it, is the session `id`: the id, or
/// the path of its transcript.
pub(crate) fn names(from: &str, id: &str) -> bool {
    let path = Path::new(from);
    from == id
        || path.extension().is_some_and(|e| e == "jsonl")
            && path.file_stem().is_some_and(|stem| stem == id)
}

/// A session file of a living process.
pub(crate) struct Living {
    pub pid: u32,
    pub id: String,
    pub background: bool,
    pub headless: bool,
    /// The id of a background job.
    pub job: Option<String>,
}

/// Whether these are the arguments of a `claude` that opens a conversation
/// that runs elsewhere or ran before.
pub(crate) fn opens(args: &[String]) -> bool {
    attached_to(args).is_some()
}

/// The session that a `claude` with these arguments was told to open.
pub(crate) fn opened_session(args: &[String]) -> Option<String> {
    match attached_to(args)? {
        Target::Session(id) => Some(id),
        Target::Job(_) => None,
    }
}

/// One `<pid>.json`, as far as it matters here. The fields beside the id are
/// not documented: one that is missing or of another form counts as absent.
struct SessionFile {
    path: PathBuf,
    json: Arc<Value>,
    info: ClaudeSessionInfo,
    started_at: u64,
    /// A job of the background service, which belongs to no process tree.
    background: bool,
    /// Run by a program, such as `claude -p` or the SDK.
    headless: bool,
    job: Option<String>,
    /// The job that the conversation of this terminal was moved to.
    parked: Option<String>,
    /// A background process that waits for work and has no conversation.
    spare: bool,
}

impl SessionFile {
    /// Whether a process that started at `start` can have written it. `None`
    /// when `start` is no time.
    fn fits(&self, start: i64) -> Option<bool> {
        let start = u64::try_from(start).ok()?;
        Some(!is_of_before(&self.path, Some(&self.json), start))
    }
}

/// The JSON at `path`, from `kept` when the file is still that one. With its
/// version when it can be kept.
#[allow(clippy::type_complexity)]
fn session_json(
    path: &Path,
    kept: Option<Kept>,
) -> std::io::Result<(Option<Arc<Value>>, Option<FileVersion>)> {
    if let Some(kept) = kept {
        let now = fs::metadata(path).ok();
        if now.is_some_and(|now| FileVersion::of(&now) == kept.version) {
            return Ok((kept.json, Some(kept.version)));
        }
    }
    #[cfg(test)]
    counted::add(&counted::READS);
    let (mut file, before) = open_regular(path)?;
    let bytes = read_up_to(&mut file, SESSION_FILE_LIMIT)?;
    let after = file.metadata()?;
    let version = FileVersion::of(&before);
    let settled = before.modified().ok().and_then(|at| at.elapsed().ok());
    let same = version == FileVersion::of(&after) && settled.is_some_and(|age| age > SETTLED);
    let json = serde_json::from_slice(&bytes).ok().map(Arc::new);
    Ok((json, same.then_some(version)))
}

/// What the file at `path` says, whose JSON is `read`. `Err` is a file that is
/// there and cannot be read now. `Ok(None)` is no file that says anything, such
/// as one left by an earlier process of this pid.
fn session_file(
    path: &Path,
    pid: u32,
    read: std::io::Result<Option<Arc<Value>>>,
) -> Result<Option<SessionFile>, ()> {
    let json = match read {
        Ok(json) => json,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) if of_an_earlier_process(path, None, pid) => return Ok(None),
        Err(_) => return Err(()),
    };
    if of_an_earlier_process(path, json.as_deref(), pid) {
        return Ok(None);
    }
    let json = json.ok_or(())?;
    let text = |key: &str| {
        json.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let Some(id) = json
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| is_valid_session_id(id))
    else {
        return Err(());
    };
    let source = text("nameSource");
    Ok(Some(SessionFile {
        path: path.to_owned(),
        info: ClaudeSessionInfo {
            id: id.to_owned(),
            name: text("name").map(str::to_owned),
            // Without the field, or with a value that is not known, the name
            // counts as given: else its `/rename` would not reach the pane.
            derived: source == Some("derived"),
            auto: source == Some("auto"),
            inner: false,
            resumed: None,
        },
        started_at: json.get("startedAt").and_then(Value::as_u64).unwrap_or(0),
        background: text("kind") == Some("bg"),
        headless: text("entrypoint").is_some_and(|e| e.starts_with("sdk")),
        job: text("jobId").map(str::to_owned),
        parked: text("parkedJobId").map(str::to_owned),
        spare: json
            .get("spare")
            .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false))),
        json,
    }))
}

/// Opens `path` when it is a regular file, without waiting on a pipe.
fn open_regular(path: &Path) -> std::io::Result<(File, fs::Metadata)> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok((file, metadata))
}

fn read_up_to(file: &mut File, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("too large"));
    }
    Ok(bytes)
}

/// Where the end of a transcript says its conversation is.
#[derive(Clone, PartialEq)]
enum Tail {
    Here,
    Moved(String),
    /// A record of a move that does not say where to.
    Broken,
    /// Neither a move nor a turn in the part that is read.
    Beyond,
}

/// With `past_turns`, turns are read over, and the answer is the last record of
/// a move however much was said after it.
fn read_tail(path: &Path, past_turns: bool) -> std::io::Result<Tail> {
    let (mut file, metadata) = open_regular(path)?;
    let length = metadata.len();
    let mut window = MOVE_FIRST_BYTES;
    loop {
        let start = length.saturating_sub(window);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        (&mut file).take(length - start).read_to_end(&mut bytes)?;
        let mut lines = bytes.split(|&b| b == b'\n');
        if start > 0 {
            lines.next();
        }
        // A line that is being written does not parse, and says nothing.
        for line in lines.rev() {
            // Most lines are turns: they are not parsed only to be passed.
            if past_turns && !line.windows(MOVE.len()).any(|w| w == MOVE.as_bytes()) {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            match record.get("type").and_then(Value::as_str) {
                Some("user" | "assistant") if !past_turns => return Ok(Tail::Here),
                Some(MOVE) => {
                    return Ok(record
                        .get("continuedInSessionId")
                        .and_then(Value::as_str)
                        .filter(|id| is_valid_session_id(id))
                        .map_or(Tail::Broken, |id| Tail::Moved(id.to_owned())));
                }
                _ => {}
            }
        }
        if start == 0 {
            return Ok(Tail::Here);
        }
        if window >= MOVE_LIMIT_BYTES {
            return Ok(Tail::Beyond);
        }
        window = (window * 4).min(MOVE_LIMIT_BYTES);
    }
}

type Version = Option<(u64, SystemTime)>;

fn version(path: &Path) -> Version {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// What is kept of the transcripts from one pass to the next.
#[derive(Default)]
pub(crate) struct Transcripts {
    places: HashMap<(PathBuf, String), PathBuf>,
    /// By the path, and whether turns were read over.
    tails: HashMap<(PathBuf, bool), (Version, Tail)>,
    /// The project folders, listed once in a pass.
    projects: HashMap<PathBuf, Vec<PathBuf>>,
    /// Which of `tails` this pass read, and as the file was then.
    read: Vec<((PathBuf, bool), Version)>,
    /// One of them grew since the pass, and says the same.
    grew: bool,
}

impl Transcripts {
    pub(crate) fn start_pass(&mut self) {
        self.projects.clear();
        self.read.clear();
        self.grew = false;
    }

    /// Whether [`Self::unchanged`] has seen one grow since the last pass.
    pub(crate) fn grew(&self) -> bool {
        self.grew
    }

    /// Whether what the last pass read still says the same. A file that only
    /// grew, as one of an agent at work does all the time, is read again and
    /// compared by what its end says.
    pub(crate) fn unchanged(&mut self) -> bool {
        let (tails, grew) = (&mut self.tails, &mut self.grew);
        self.read.iter_mut().all(|(key, was)| {
            let now = version(&key.0);
            if now == *was {
                return true;
            }
            let said = tails.get_mut(key);
            let same = said.is_some_and(|(at, tail)| {
                let same = read_tail(&key.0, key.1).is_ok_and(|read| read == *tail);
                if same {
                    *at = now;
                }
                same
            });
            if same {
                *was = now;
                *grew = true;
            }
            same
        })
    }

    /// The transcript of this session, in whichever project it is.
    pub(crate) fn place(&mut self, projects: &Path, id: &str) -> Option<PathBuf> {
        let key = (projects.to_owned(), id.to_owned());
        if let Some(path) = self.places.get(&key).filter(|path| path.is_file()) {
            return Some(path.clone());
        }
        let name = format!("{id}.jsonl");
        let path = self
            .projects
            .entry(projects.to_owned())
            .or_insert_with(|| {
                let entries = fs::read_dir(projects).into_iter().flatten().flatten();
                entries.map(|entry| entry.path()).collect()
            })
            .iter()
            .map(|project| project.join(&name))
            .filter(|path| path.is_file())
            .max_by_key(|path| version(path).map(|v| v.1))?;
        self.places.insert(key, path.clone());
        Some(path)
    }

    fn tail(&mut self, path: &Path, past_turns: bool) -> Option<Tail> {
        let now = version(path);
        let key = (path.to_owned(), past_turns);
        self.read.push((key.clone(), now));
        if let Some((was, tail)) = self.tails.get(&key) {
            if *was == now {
                return Some(tail.clone());
            }
        }
        let tail = read_tail(path, past_turns).ok()?;
        self.tails.insert(key, (now, tail.clone()));
        Some(tail)
    }

    /// Whether the part that is read of the transcript of `id` has a record of
    /// a move, also one that the person went on after.
    fn has_move(&mut self, projects: &Path, id: &str) -> bool {
        let Some(path) = self.place(projects, id) else {
            return false;
        };
        matches!(self.tail(&path, true), Some(Tail::Moved(_) | Tail::Broken))
    }

    /// Where the conversation `id` went: `id` and every session after it.
    /// `parked` says that a move is known of. `None` when it cannot be told.
    fn moves(&mut self, projects: &Path, id: &str, parked: bool) -> Option<Vec<String>> {
        self.follow(id, parked, &mut |this, id| Some(this.place(projects, id)))
    }

    /// As [`Self::moves`], with the transcript of a session where `place`
    /// finds it. `place` gives `None` when it cannot be told.
    pub(crate) fn follow(
        &mut self,
        id: &str,
        parked: bool,
        place: &mut dyn FnMut(&mut Self, &str) -> Option<Option<PathBuf>>,
    ) -> Option<Vec<String>> {
        let mut chain = vec![id.to_owned()];
        loop {
            // Only the first can be without one: nothing was said in it yet.
            let Some(path) = place(self, &chain[chain.len() - 1])? else {
                return Some(chain);
            };
            match self.tail(&path, false)? {
                Tail::Here => return Some(chain),
                Tail::Beyond => return (!parked && chain.len() == 1).then_some(chain),
                Tail::Broken => return None,
                Tail::Moved(next) => {
                    let again = chain.contains(&next) || chain.len() > MAX_MOVES;
                    if again || place(self, &next)?.is_none() {
                        return None;
                    }
                    chain.push(next);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum OnUnknown {
    /// Return `Detection::Unknown` so the caller keeps what it already has.
    Keep,
    /// Treat unknown ancestry as not inner (used by the one-shot move from the
    /// old app, which has no second try after stopping the old app).
    Take,
}

pub(crate) enum Inner {
    Yes,
    No,
    /// Persistent unreadable ancestry (unreadable name, missing/cycle parent, bad file).
    UnknownStable,
    /// Transient race while reading an ancestor's start time.
    UnknownTransient,
}

/// Whether `pid` is an inner `claude` below `shell`, meaning another agent
/// sits above `pid` up to and including `shell` itself (so `exec claude`,
/// `exec agy`, `exec codex`, and `exec claude attach` are all detected):
/// a Claude Code (interactive, `-p`, job, or `claude attach`), `agy`, or Codex.
///
/// Returns `Some(true)` when another agent sits above `pid`, `Some(false)` when
/// the full way up to `shell` was read with no agent, and `None` when the way
/// up could not be read (e.g. a process just ended, a session file is
/// unreadable, or `shell` cannot be reached).
#[cfg(test)]
pub(crate) fn is_inner(
    shell: u32,
    pid: u32,
    children: &Children,
    folder: &Folder,
    names: &dyn Fn(u32) -> Option<Vec<u8>>,
) -> Option<bool> {
    match classify_inner(shell, pid, children, folder, &|_| Vec::new(), names) {
        Inner::Yes => Some(true),
        Inner::No => Some(false),
        Inner::UnknownStable | Inner::UnknownTransient => None,
    }
}

pub(crate) fn classify_inner(
    shell: u32,
    pid: u32,
    children: &Children,
    folder: &Folder,
    args: &dyn Fn(u32) -> Vec<String>,
    names: &dyn Fn(u32) -> Option<Vec<u8>>,
) -> Inner {
    let Some(ancestors) = children.ancestors_up_to(shell, pid) else {
        return Inner::UnknownStable;
    };
    let mut unknown: Option<Inner> = None;
    let mark_unknown = |slot: &mut Option<Inner>, next: Inner| {
        if !matches!(*slot, Some(Inner::UnknownTransient)) {
            *slot = Some(next);
        }
    };
    for ancestor in ancestors {
        match folder.files.get(&ancestor) {
            Some(Err(())) => mark_unknown(&mut unknown, Inner::UnknownStable),
            Some(Ok(Some(file))) if !file.spare => match (folder.starts)(ancestor) {
                None => mark_unknown(&mut unknown, Inner::UnknownTransient),
                Some(start) => match file.fits(start) {
                    Some(true) => return Inner::Yes,
                    Some(false) => {}
                    None => mark_unknown(&mut unknown, Inner::UnknownTransient),
                },
            },
            None | Some(Ok(_)) => {}
        }
        let anc_args = args(ancestor);
        if attached_to(&anc_args).is_some() {
            return Inner::Yes;
        }
        match names(ancestor) {
            None => mark_unknown(&mut unknown, Inner::UnknownStable),
            Some(proc_name) => {
                if is_agent_process_name(&proc_name) {
                    return Inner::Yes;
                }
                // A `claude` ancestor with no session file whose arguments could not
                // be read once may be `claude attach` (which writes no session file).
                if anc_args.is_empty() && proc_name == b"claude" {
                    mark_unknown(&mut unknown, Inner::UnknownTransient);
                }
            }
        }
    }
    unknown.unwrap_or(Inner::No)
}

enum AncestryUse {
    Skip,
    Use { inner: bool },
    Unknown(ScanUnknown),
}

/// Single decision table for both a `claude` with a session file and a
/// `claude attach` candidate.
fn check_ancestry(
    ancestry: Ancestry<'_>,
    pid: u32,
    folder: &Folder,
    args: &dyn Fn(u32) -> Vec<String>,
) -> AncestryUse {
    let Some((shell, children, names, on_unknown)) = ancestry else {
        return AncestryUse::Use { inner: false };
    };
    match (
        classify_inner(shell, pid, children, folder, args, names),
        on_unknown,
    ) {
        (Inner::Yes, _) => AncestryUse::Skip,
        (Inner::No, _) => AncestryUse::Use { inner: false },
        (Inner::UnknownStable, OnUnknown::Keep) => {
            AncestryUse::Unknown(ScanUnknown::StableAncestry)
        }
        (Inner::UnknownTransient, OnUnknown::Keep) => {
            AncestryUse::Unknown(ScanUnknown::TransientAncestry)
        }
        (Inner::UnknownStable | Inner::UnknownTransient, OnUnknown::Take) => {
            AncestryUse::Use { inner: true }
        }
    }
}

fn is_agent_process_name(name: &[u8]) -> bool {
    crate::deliver::agent::AGENTS
        .iter()
        .any(|agent| agent.names.contains(&name))
}

/// What runs in the terminal whose processes are `tree`, shallowest first.
fn detect(
    folder: &Folder,
    tree: &[u32],
    args: &dyn Fn(u32) -> Vec<String>,
    transcripts: &mut Transcripts,
) -> Detection {
    detect_if(folder, tree, args, transcripts, &|_, _| true, None)
}

/// As [`detect`], for a tree from the process table. The table and the session
/// files are not of one moment, so the process whose file is taken is asked
/// again.
#[allow(clippy::too_many_arguments)]
fn detect_in_table(
    folder: &Folder,
    shell: u32,
    children: &Children,
    tree: &[u32],
    args: &dyn Fn(u32) -> Vec<String>,
    names: &dyn Fn(u32) -> Option<Vec<u8>>,
    on_unknown: OnUnknown,
    transcripts: &mut Transcripts,
) -> (Detection, ScanUnknown) {
    let wrote = |pid, file: &SessionFile| folder.wrote(pid, file);
    let (detection, _, unknown) = detect_if_with_pid(
        folder,
        tree,
        args,
        transcripts,
        &wrote,
        Some((shell, children, names, on_unknown)),
    );
    (detection, unknown)
}

type Ancestry<'a> = Option<(
    u32,
    &'a Children,
    &'a dyn Fn(u32) -> Option<Vec<u8>>,
    OnUnknown,
)>;

/// As [`detect`]. Nothing is known when `wrote` does not hold for the process
/// whose file is taken. An inner `claude` started by another agent is never
/// returned as the tab's conversation (#558); when who started a `claude`
/// cannot be told, `Detection::Unknown` is returned so what was known stays.
fn detect_if(
    folder: &Folder,
    tree: &[u32],
    args: &dyn Fn(u32) -> Vec<String>,
    transcripts: &mut Transcripts,
    wrote: &dyn Fn(u32, &SessionFile) -> bool,
    ancestry: Ancestry<'_>,
) -> Detection {
    detect_if_with_pid(folder, tree, args, transcripts, wrote, ancestry).0
}

fn detect_if_with_pid(
    folder: &Folder,
    tree: &[u32],
    args: &dyn Fn(u32) -> Vec<String>,
    transcripts: &mut Transcripts,
    wrote: &dyn Fn(u32, &SessionFile) -> bool,
    ancestry: Ancestry<'_>,
) -> (Detection, Option<u32>, ScanUnknown) {
    let mut candidates: Vec<((u64, usize), u32, &SessionFile)> = Vec::new();
    let mut helpers = Vec::new();
    let mut unreadable = false;
    for (idx, pid) in tree.iter().enumerate() {
        match folder.files.get(pid) {
            None | Some(Ok(None)) => {}
            Some(Err(())) => unreadable = true,
            // A job runs under the background service, which hangs under
            // the tab that started it first: it is not of this tab for that.
            Some(Ok(Some(file))) if file.background => {}
            Some(Ok(Some(file))) if file.headless => helpers.push(file.info.id.clone()),
            Some(Ok(Some(file))) => {
                candidates.push(((file.started_at, idx), *pid, file));
            }
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut own: Option<(u32, &SessionFile, Option<String>, bool)> = None;
    for (_, pid, file) in candidates {
        let resumed = opened_session(&args(pid));
        // After its arguments, so that these are of the same process.
        if !wrote(pid, file) {
            return (Detection::Unknown, None, ScanUnknown::None);
        }
        let inner = match check_ancestry(ancestry, pid, folder, args) {
            AncestryUse::Skip => continue,
            AncestryUse::Use { inner } => inner,
            AncestryUse::Unknown(kind) => return (Detection::Unknown, None, kind),
        };
        own = Some((pid, file, resumed, inner));
        break;
    }
    if let Some((pid, file, resumed, inner)) = own {
        let found = |info: ClaudeSessionInfo| {
            (
                Detection::Found(ClaudeSessionInfo {
                    resumed: resumed.clone(),
                    inner,
                    ..info
                }),
                Some(pid),
                ScanUnknown::None,
            )
        };
        let parked = file.parked.as_deref();
        let unsure = || {
            (
                Detection::Unsure(Some(file.info.clone())),
                None,
                ScanUnknown::None,
            )
        };
        let Some(chain) = transcripts.moves(&folder.projects, &file.info.id, parked.is_some())
        else {
            return unsure();
        };
        // Without a move, a `parkedJobId` is left from an earlier conversation.
        if chain.len() == 1 {
            let renamed = parked.is_some_and(|job| folder.resumed_from(job, &file.info.id, args))
                && !transcripts.has_move(&folder.projects, &file.info.id);
            if renamed {
                return unsure();
            }
            return found(file.info.clone());
        }
        let elsewhere = folder.jobs().any(|job| {
            parked.is_some() && job.job.as_deref() == parked && !chain.contains(&job.info.id)
        });
        return if elsewhere {
            unsure()
        } else {
            found(end_of(folder, &chain))
        };
    }
    // A terminal attached to a job writes no file of its own.
    let mut attached: Option<(u32, Target, bool)> = None;
    for &pid in tree.iter().filter(|pid| !folder.files.contains_key(pid)) {
        if let Some(target) = attached_to(&args(pid)) {
            let inner = match check_ancestry(ancestry, pid, folder, args) {
                AncestryUse::Skip => continue,
                AncestryUse::Use { inner } => inner,
                AncestryUse::Unknown(kind) => return (Detection::Unknown, None, kind),
            };
            attached = Some((pid, target, inner));
            break;
        }
    }
    if let Some((pid, target, inner)) = attached {
        let job = folder
            .jobs()
            .filter(|job| match &target {
                Target::Job(id) => job.job.as_ref() == Some(id),
                Target::Session(id) => &job.info.id == id,
            })
            .filter(|job| transcripts.place(&folder.projects, &job.info.id).is_some())
            .max_by_key(|job| job.started_at);
        let chain = job.and_then(|job| transcripts.moves(&folder.projects, &job.info.id, true));
        return chain.map_or(
            (Detection::Unsure(None), None, ScanUnknown::None),
            |chain| {
                (
                    Detection::Found(ClaudeSessionInfo {
                        inner,
                        ..end_of(folder, &chain)
                    }),
                    Some(pid),
                    ScanUnknown::None,
                )
            },
        );
    }
    if unreadable {
        (Detection::Unknown, None, ScanUnknown::None)
    } else if helpers.is_empty() {
        (Detection::Gone, None, ScanUnknown::None)
    } else {
        (Detection::Helpers(helpers), None, ScanUnknown::None)
    }
}

/// The last session of `chain`, with the name of its job if one runs it.
fn end_of(folder: &Folder, chain: &[String]) -> ClaudeSessionInfo {
    let id = &chain[chain.len() - 1];
    folder.jobs().find(|job| &job.info.id == id).map_or_else(
        || ClaudeSessionInfo {
            id: id.clone(),
            name: None,
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        },
        |job| job.info.clone(),
    )
}

/// What a `claude` command was told to open.
enum Target {
    Job(String),
    Session(String),
}

fn attached_to(args: &[String]) -> Option<Target> {
    let (program, rest) = args.split_first()?;
    let claude = Path::new(program)
        .file_name()
        .is_some_and(|n| n == "claude")
        || program.contains("/claude/");
    match rest.first().map(String::as_str) {
        _ if !claude => None,
        // The service and its own children carry other commands' arguments.
        Some("daemon" | "bg-pty-host" | "bg-spare") => None,
        Some("attach") => rest.get(1).cloned().map(Target::Job),
        _ => resumed(rest).map(Target::Session),
    }
}

/// The value of `--resume` among `args`.
fn resumed(args: &[String]) -> Option<String> {
    args.iter()
        .enumerate()
        .find_map(|(at, arg)| match arg.strip_prefix("--resume=") {
            Some(value) => Some(value.to_owned()),
            None if arg == "--resume" || arg == "-r" => args.get(at + 1).cloned(),
            None => None,
        })
}

/// The arguments of a live process, its program first. Empty when they cannot
/// be read.
pub(crate) fn process_args(pid: u32) -> Vec<String> {
    process_args_and_names(pid).0
}

/// [`process_args`], and the names of the variables that the process was
/// started with. Their values are left where they are. macOS shows no names for
/// a program of the system.
pub(crate) fn process_args_and_names(pid: u32) -> (Vec<String>, Vec<String>) {
    let nothing = Default::default;
    let Ok(pid) = c_int::try_from(pid) else {
        return nothing();
    };
    if pid <= 0 {
        return nothing();
    }
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = 0;
    // SAFETY: a null buffer asks for the size only.
    let sized = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || size <= size_of::<c_int>() {
        return nothing();
    }
    let mut buffer = vec![0u8; size];
    // SAFETY: `size` is the length of `buffer`.
    let read = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 || size <= size_of::<c_int>() {
        return nothing();
    }
    buffer.truncate(size);
    // The count of arguments, the path of the program, padding, the arguments.
    let (count, rest) = buffer.split_at(size_of::<c_int>());
    let count = c_int::from_ne_bytes(count.try_into().unwrap_or_default());
    let start = rest
        .iter()
        .position(|&b| b == 0)
        .and_then(|end| rest[end..].iter().position(|&b| b != 0).map(|at| end + at));
    let Some(start) = start else {
        return nothing();
    };
    let mut texts = rest[start..].split(|&b| b == 0);
    let args = texts
        .by_ref()
        .take(usize::try_from(count).unwrap_or(0))
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    // The variables follow, up to an empty text.
    let names = texts
        .take_while(|text| !text.is_empty())
        .filter_map(|text| text.split(|&b| b == b'=').next())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    (args, names)
}

fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = c_int::try_from(pid).ok()?;
    // SAFETY: an all-zero `proc_bsdinfo` is valid, and its size is passed.
    unsafe {
        let mut bsd: libc::proc_bsdinfo = zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as c_int;
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut bsd).cast(), size);
        (read == size).then_some(bsd)
    }
}

/// When this process started, in seconds since 1970.
pub(crate) fn process_start(pid: u32) -> Option<i64> {
    bsd_info(pid).map(|bsd| bsd.pbi_start_tvsec as i64)
}

/// When this process started, in nanoseconds since 1970.
pub(crate) fn process_start_ns(pid: u32) -> Option<u64> {
    let bsd = bsd_info(pid)?;
    let secs = bsd.pbi_start_tvsec;
    let usecs = bsd.pbi_start_tvusec;
    Some(
        secs.saturating_mul(1_000_000_000)
            .saturating_add(usecs.saturating_mul(1_000)),
    )
}

/// Process group ID of `pid`.
pub(crate) fn process_pgid(pid: u32) -> Option<u32> {
    bsd_info(pid).map(|bsd| bsd.pbi_pgid)
}

/// The name of this process (`pbi_name`, falling back to `pbi_comm`).
pub(crate) fn process_name(pid: u32) -> Option<Vec<u8>> {
    #[cfg(test)]
    if let Some(found) =
        TEST_PROCESS_NAMES.with(|m| m.borrow().as_ref().map(|m| m.get(&pid).cloned()))
    {
        return found;
    }
    let bsd = bsd_info(pid)?;
    let long = bsd.pbi_name.first().is_some_and(|&c| c != 0);
    let letters: &[libc::c_char] = if long { &bsd.pbi_name } else { &bsd.pbi_comm };
    let letters = letters.iter().take_while(|&&c| c != 0);
    Some(letters.map(|&c| c as u8).collect())
}

/// When the Mac started, in seconds since 1970.
pub(crate) fn mac_start() -> Option<u64> {
    // SAFETY: an all-zero `timeval` is valid, and its size is passed.
    unsafe {
        let mut time: libc::timeval = zeroed();
        let mut size = size_of::<libc::timeval>();
        let read = libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut time).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        );
        (read == 0).then(|| u64::try_from(time.tv_sec).ok())?
    }
}

/// Whether the session file at `path` was left by an earlier process that had
/// the id `pid`. Its start time as written says so. Without one, the time the
/// session started, else, also for a file that cannot be read, the time it was
/// written, but only from before the start of the Mac: these are not exact, and
/// a conversation that runs must not count as gone.
fn of_an_earlier_process(path: &Path, json: Option<&Value>, pid: u32) -> bool {
    process_start(pid)
        .and_then(|start| u64::try_from(start).ok())
        .is_some_and(|start| is_of_before(path, json, start))
}

/// [`of_an_earlier_process`] for a process that started at `start`.
fn is_of_before(path: &Path, json: Option<&Value>, start: u64) -> bool {
    if let Some(written) = json.and_then(|j| j["procStart"].as_str()) {
        return !crate::old_install::same_start(written, start * 1_000_000);
    }
    // In milliseconds since 1970; a smaller number is no time.
    let millis = json
        .and_then(|j| j["startedAt"].as_u64())
        .filter(|millis| *millis > 1_000_000_000_000);
    let then = millis.map(|millis| millis / 1000).or_else(|| {
        let written = fs::metadata(path).ok()?.modified().ok()?;
        Some(written.duration_since(UNIX_EPOCH).ok()?.as_secs())
    });
    then.is_some_and(|then| then + 2 < start && mac_start().is_some_and(|boot| then < boot))
}

/// Reads `<sessions_dir>/<pid>.json` for each PID in `pids` (ordered shallowest
/// to deepest) and returns the conversation of that terminal: the one with the
/// highest `startedAt`, the deepest of equals, followed to the background job
/// that it was moved to. Jobs and headless runs are never it.
pub fn read_session_in(sessions_dir: &Path, pids: &[u32]) -> Option<ClaudeSessionInfo> {
    let folder = Folder::load(sessions_dir);
    match detect(&folder, pids, &|_| Vec::new(), &mut Transcripts::default()) {
        Detection::Found(info) => Some(info),
        _ => None,
    }
}

/// Lists numeric `<pid>.json` stems present in `sessions_dir`, avoiding full
/// OS process enumeration when no Claude sessions exist. Also says whether the
/// folder is there and could not be listed.
fn session_file_pids(sessions_dir: &Path) -> (HashSet<u32>, bool) {
    let mut out = HashSet::new();
    let entries = match fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(error) => return (out, error.kind() != std::io::ErrorKind::NotFound),
    };
    let mut unreadable = false;
    for entry in entries {
        let Ok(entry) = entry else {
            unreadable = true;
            continue;
        };
        let name = entry.file_name();
        let pid = name.to_str().and_then(|n| n.strip_suffix(".json"));
        if let Some(pid) = pid.and_then(|stem| stem.parse::<u32>().ok()) {
            if pid > 0 {
                out.insert(pid);
            }
        }
    }
    (out, unreadable)
}

/// [`Children::under`] of `root_pid` in these `(pid, ppid)` pairs.
#[cfg(test)]
fn descendants_bfs(root_pid: u32, edges: &[(u32, u32)]) -> Vec<u32> {
    Children::of(edges).under(root_pid)
}

/// [`listed_table`] as `(pid, ppid)` pairs.
fn process_table() -> Option<Vec<(u32, u32)>> {
    listed_table().map(pairs_of)
}

/// The living processes of this user, from one call. `None` when they have to
/// be asked one by one.
fn listed_table() -> Option<Vec<Listed>> {
    // SAFETY: these only say who this process is.
    let (ppid, uid) = unsafe { (libc::getppid(), libc::geteuid()) };
    let asker = Asker {
        pid: std::process::id(),
        ppid: u32::try_from(ppid).ok()?,
        uid,
    };
    let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    // The table can grow between the two calls.
    for _ in 0..3 {
        let mut size = 0;
        // SAFETY: a null buffer asks for the size only.
        let sized = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if sized != 0 {
            return None;
        }
        size += size / 8;
        let mut answer = vec![0u8; size];
        // SAFETY: `size` is the length of `answer`.
        let read = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                answer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read == 0 {
            return listed(answer.get(..size)?, &asker, |pid| {
                process_start(pid).is_some()
            });
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
            return None;
        }
    }
    None
}

/// Who asks for the process table.
struct Asker {
    pid: u32,
    ppid: u32,
    uid: u32,
}

/// The size of a `struct kinfo_proc` of macOS, which `libc` does not have, and
/// where its fields are that matter here (`sys/sysctl.h`, 64 bit).
const KINFO: usize = 648;
/// The start of the process, a `struct timeval`.
const KINFO_START: usize = 0;
const KINFO_FLAGS: usize = 32;
const KINFO_STATE: usize = 36;
const KINFO_PID: usize = 40;
const KINFO_UID: usize = 420;
const KINFO_PPID: usize = 560;
/// `P_WEXIT` of `sys/proc.h`: the process has begun to exit.
const EXITS: u32 = 0x2000;

/// The processes in the answer of the kernel, without what single questions do not
/// give: processes of other users, unless root asks, and those that ended.
/// One that has begun to exit is there for a while longer, and at some point it
/// answers no question any more: `answers` is asked about these.
/// `None` when the answer has not the expected form, or the asker is not in it
/// as expected: then the places of the fields may be others.
fn listed(answer: &[u8], asker: &Asker, answers: impl Fn(u32) -> bool) -> Option<Vec<Listed>> {
    let (processes, rest) = answer.as_chunks::<KINFO>();
    if processes.is_empty() || !rest.is_empty() {
        return None;
    }
    let mut found = Vec::new();
    let mut asks = false;
    for one in processes {
        let number = |at: usize| {
            let bytes = one.get(at..at + 4)?.try_into().ok()?;
            Some(u32::from_ne_bytes(bytes))
        };
        let (pid, ppid, uid) = (number(KINFO_PID)?, number(KINFO_PPID)?, number(KINFO_UID)?);
        let seconds = one.get(KINFO_START..KINFO_START + 8)?.try_into().ok()?;
        let started_us = u64::from_ne_bytes(seconds)
            .saturating_mul(1_000_000)
            .saturating_add(u64::from(number(KINFO_START + 8)?));
        if pid == asker.pid {
            asks = ppid == asker.ppid && uid == asker.uid;
        }
        let ended = u32::from(one[KINFO_STATE]) == libc::SZOMB;
        let exits = number(KINFO_FLAGS)? & EXITS != 0;
        let ours = uid == asker.uid || asker.uid == 0;
        if pid > 0 && !ended && ours && (!exits || answers(pid)) {
            found.push(Listed {
                pid,
                ppid,
                started_us,
            });
        }
    }
    asks.then_some(found)
}

/// [`listed`] as `(pid, ppid)` pairs.
#[cfg(test)]
fn pairs(answer: &[u8], asker: &Asker, answers: impl Fn(u32) -> bool) -> Option<Vec<(u32, u32)>> {
    listed(answer, asker, answers).map(pairs_of)
}

fn pairs_of(listed: Vec<Listed>) -> Vec<(u32, u32)> {
    listed.iter().map(|one| (one.pid, one.ppid)).collect()
}

/// A process of the table, with its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    /// Unix microseconds, as `proc_bsdinfo` says it.
    pub(crate) started_us: u64,
}

/// [`list_pid_ppid`] with the start of each process.
pub(crate) fn list_processes() -> Vec<Listed> {
    listed_table().unwrap_or_else(listed_one_by_one)
}

/// Lists `(pid, ppid)` for the living processes of this user.
pub(crate) fn list_pid_ppid() -> Vec<(u32, u32)> {
    #[cfg(test)]
    counted::add(&counted::TABLES);
    list_from(process_table())
}

fn list_from(table: Option<Vec<(u32, u32)>>) -> Vec<(u32, u32)> {
    table.unwrap_or_else(one_by_one)
}

/// [`listed_one_by_one`] as `(pid, ppid)` pairs.
fn one_by_one() -> Vec<(u32, u32)> {
    pairs_of(listed_one_by_one())
}

/// The process table with one question for each process (`libproc`).
fn listed_one_by_one() -> Vec<Listed> {
    // SAFETY: Standard macOS libproc `proc_listpids` + `proc_pidinfo` calls.
    unsafe {
        let bytes = libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0);
        if bytes <= 0 {
            return Vec::new();
        }
        let capacity = (bytes as usize / size_of::<libc::pid_t>()) + 64;
        let mut pids = vec![0 as libc::pid_t; capacity];
        let written = libc::proc_listpids(
            PROC_ALL_PIDS,
            0,
            pids.as_mut_ptr().cast(),
            (pids.len() * size_of::<libc::pid_t>()) as c_int,
        );
        if written <= 0 {
            return Vec::new();
        }
        let count = written as usize / size_of::<libc::pid_t>();
        let mut out = Vec::with_capacity(count);
        for &pid in &pids[..count] {
            if pid <= 0 {
                continue;
            }
            let mut bsd: libc::proc_bsdinfo = zeroed();
            let bsd_sz = size_of::<libc::proc_bsdinfo>() as c_int;
            if libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut bsd).cast(),
                bsd_sz,
            ) == bsd_sz
            {
                out.push(Listed {
                    pid: pid as u32,
                    ppid: bsd.pbi_ppid,
                    started_us: bsd
                        .pbi_start_tvsec
                        .saturating_mul(1_000_000)
                        .saturating_add(bsd.pbi_start_tvusec),
                });
            }
        }
        out
    }
}

/// Maximum tail window read on the first pass when reverse-scanning a Claude
/// Code `.jsonl` transcript (avoids loading multi-megabyte transcripts into
/// memory on every `Working -> Done` transition).
const JSONL_TAIL_WINDOW_BYTES: u64 = 256 * 1024;

/// Extracted latest assistant turn for a Claude Code session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantTurn {
    /// Stable identifier for anti-loop deduplication (JSONL `uuid` / `message.id`
    /// or content hash for fallback snapshots).
    pub turn_key: String,
    /// Plain assistant text concatenated across text content blocks.
    pub text: String,
    /// True when the assistant turn already invoked `AskUserQuestion`.
    pub used_ask_user_question: bool,
}

/// Encodes a working directory path to Claude Code's project directory name
/// under `~/.claude/projects/` (non-alphanumeric characters map to `-`).
pub fn encode_project_dir(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Default Claude projects root (`$HOME/.claude/projects`).
pub fn default_projects_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude").join("projects"))
}

/// Resolves the latest assistant turn for `cwd` under `$HOME/.claude/projects`.
pub fn find_latest_assistant_turn(cwd: &Path) -> Option<AssistantTurn> {
    let base = default_projects_dir()?;
    find_latest_assistant_turn_for_session(&base, cwd, None)
}

/// Resolves the latest assistant turn for `cwd` under an explicit `projects_dir`.
pub fn find_latest_assistant_turn_in(projects_dir: &Path, cwd: &Path) -> Option<AssistantTurn> {
    find_latest_assistant_turn_for_session(projects_dir, cwd, None)
}

/// Resolves the latest assistant turn for `cwd`, preferring the exact
/// `<session_id>.jsonl` transcript when `session_id` is known (preventing
/// cross-tab misreads when multiple Claude Code tabs share the same folder),
/// and falling back to the newest `.jsonl` file in the project directory.
pub fn find_latest_assistant_turn_for_session(
    projects_dir: &Path,
    cwd: &Path,
    session_id: Option<&str>,
) -> Option<AssistantTurn> {
    let dir = projects_dir.join(encode_project_dir(cwd));
    if let Some(id) = session_id.filter(|id| is_valid_session_id(id)) {
        let exact = dir.join(format!("{id}.jsonl"));
        if exact.is_file() {
            if let Some(turn) = extract_latest_assistant_turn_from_file(&exact) {
                return Some(turn);
            }
        }
    }
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| modified >= *t) {
            best = Some((modified, path));
        }
    }
    let (_, path) = best?;
    extract_latest_assistant_turn_from_file(&path)
}

/// The latest assistant turn of the conversation `session_id` and of no other.
pub fn assistant_turn_of(
    projects_dir: &Path,
    cwd: &Path,
    session_id: &str,
) -> Option<AssistantTurn> {
    let dir = projects_dir.join(encode_project_dir(cwd));
    let id = Some(session_id).filter(|id| is_valid_session_id(id))?;
    extract_latest_assistant_turn_from_file(&dir.join(format!("{id}.jsonl")))
}

/// Reverse-scans a Claude Code `.jsonl` transcript file and extracts the latest
/// `type == "assistant"` record, starting with a 256 KiB tail seek so large
/// transcripts are not loaded completely into memory.
pub fn extract_latest_assistant_turn_from_file(path: &Path) -> Option<AssistantTurn> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len == 0 {
        return None;
    }

    let mut window = JSONL_TAIL_WINDOW_BYTES.min(file_len);
    loop {
        let start = file_len.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = Vec::with_capacity((file_len - start) as usize);
        file.read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        let slice = if start > 0 {
            match text.find('\n') {
                Some(idx) => &text[idx + 1..],
                None => "",
            }
        } else {
            &text
        };
        if let Some(turn) = scan_jsonl_tail(slice) {
            return Some(turn);
        }
        if start == 0 {
            return None;
        }
        window = window.saturating_mul(4).min(file_len);
    }
}

fn scan_jsonl_tail(text: &str) -> Option<AssistantTurn> {
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(turn) = parse_assistant_record(&val) {
            return Some(turn);
        }
    }
    None
}

fn parse_assistant_record(val: &Value) -> Option<AssistantTurn> {
    let message = val.get("message")?;
    let content = message.get("content")?;

    let mut used_ask_user_question = false;
    let mut text_parts: Vec<String> = Vec::new();

    match content {
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                text_parts.push(trimmed.to_owned());
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        if block.get("name").and_then(Value::as_str) == Some("AskUserQuestion") {
                            used_ask_user_question = true;
                        }
                    }
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() {
                                text_parts.push(trimmed.to_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => return None,
    }

    let text = text_parts.join("\n");
    if text.is_empty() && !used_ask_user_question {
        return None;
    }

    let turn_key = val
        .get("uuid")
        .and_then(Value::as_str)
        .or_else(|| message.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| hash_text(&text));

    Some(AssistantTurn {
        turn_key,
        text,
        used_ask_user_question,
    })
}

/// Fallback extractor when no Claude Code JSONL transcript is available: builds
/// an [`AssistantTurn`] from trailing terminal snapshot lines.
pub fn from_tail_lines(lines: &[String]) -> Option<AssistantTurn> {
    let cleaned: Vec<String> = lines
        .iter()
        .map(|l| l.trim_end().to_owned())
        .filter(|l| !l.trim().is_empty())
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let tail_start = cleaned.len().saturating_sub(24);
    let text = cleaned[tail_start..].join("\n");
    Some(AssistantTurn {
        turn_key: format!("tail:{}", hash_text(&text)),
        text,
        used_ask_user_question: false,
    })
}

fn hash_text(text: &str) -> String {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
#[path = "claude_session_same_tests.rs"]
mod same_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rusterm-claude-session-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_session_ids_and_rejects_shell_injection() {
        assert!(is_valid_session_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_valid_session_id("sess_ABC123-xyz"));
        assert!(is_valid_session_id(&"a".repeat(128)));

        assert!(!is_valid_session_id(""));
        assert!(!is_valid_session_id(&"a".repeat(129)));
        assert!(!is_valid_session_id("abc; rm -rf /"));
        assert!(!is_valid_session_id("abc && touch /tmp/x"));
        assert!(!is_valid_session_id("abc$(id)"));
        assert!(!is_valid_session_id("abc`id`"));
        assert!(!is_valid_session_id("abc def"));
        assert!(!is_valid_session_id("abc\ndef"));
        assert!(!is_valid_session_id("abc\"def"));
        assert!(!is_valid_session_id("abc'def"));
        assert!(!is_valid_session_id("../etc/passwd"));
        assert!(!is_valid_session_id("中文"));
    }

    fn info(id: &str, name: Option<&str>) -> ClaudeSessionInfo {
        ClaudeSessionInfo {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        }
    }

    #[test]
    fn read_session_in_parses_valid_and_ignores_missing_or_bad_files() {
        let dir = scratch("basic");
        assert_eq!(read_session_in(&dir, &[101, 202]), None);

        fs::write(dir.join("101.json"), b"not json").unwrap();
        fs::write(dir.join("102.json"), br#"{"pid":102}"#).unwrap();
        fs::write(dir.join("103.json"), br#"{"sessionId": 12345}"#).unwrap();
        assert_eq!(read_session_in(&dir, &[101, 102, 103]), None);

        fs::write(
            dir.join("202.json"),
            br#"{"pid":202,"sessionId":"550e8400-e29b-41d4-a716-446655440000","cwd":"/tmp"}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_in(&dir, &[101, 102, 103, 202]),
            Some(info("550e8400-e29b-41d4-a716-446655440000", None))
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_name_that_claude_made_up_is_marked_as_derived() {
        let dir = scratch("name-source");
        for (source, derived) in [
            (r#","nameSource":"derived""#, true),
            (r#","nameSource":"user""#, false),
            (r#","nameSource":"later""#, false),
            (r#","nameSource":7"#, false),
            ("", false),
        ] {
            let file = format!(r#"{{"sessionId":"one","name":"main-1a"{source}}}"#);
            fs::write(dir.join("101.json"), file).unwrap();
            let read = read_session_in(&dir, &[101]).expect(source);
            let said = serde_json::to_value(read).unwrap();
            assert_eq!(said["derived"] == true, derived, "{source}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_session_in_parses_name_trims_whitespace_and_ignores_empty() {
        let dir = scratch("name");
        fs::write(
            dir.join("101.json"),
            br#"{"pid":101,"sessionId":"sess-named","name":"  qa:console  "}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_in(&dir, &[101]),
            Some(info("sess-named", Some("qa:console")))
        );

        fs::write(
            dir.join("102.json"),
            br#"{"pid":102,"sessionId":"sess-empty-name","name":"   "}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_in(&dir, &[102]),
            Some(info("sess-empty-name", None))
        );

        fs::write(
            dir.join("103.json"),
            br#"{"pid":103,"sessionId":"sess-non-string-name","name":42}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_in(&dir, &[103]),
            Some(info("sess-non-string-name", None))
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_session_in_rejects_unsafe_ids_and_keeps_valid_fallback() {
        let dir = scratch("unsafe");
        fs::write(
            dir.join("100.json"),
            br#"{"sessionId":"safe-id_01","startedAt":1000}"#,
        )
        .unwrap();
        fs::write(
            dir.join("200.json"),
            br#"{"sessionId":"bad;touch /tmp/pwn","startedAt":9999}"#,
        )
        .unwrap();

        assert_eq!(
            read_session_in(&dir, &[100, 200]),
            Some(info("safe-id_01", None))
        );
        assert_eq!(read_session_in(&dir, &[200]), None);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_session_in_prefers_most_recent_started_at_then_deepest_pid() {
        let dir = scratch("multi");
        // Without startedAt: later (deeper) PID wins.
        fs::write(dir.join("10.json"), br#"{"sessionId":"outer-sess"}"#).unwrap();
        fs::write(dir.join("20.json"), br#"{"sessionId":"inner-sess"}"#).unwrap();
        assert_eq!(
            read_session_in(&dir, &[10, 20]),
            Some(info("inner-sess", None))
        );

        // With startedAt: newer startedAt wins even if earlier in pids slice.
        fs::write(
            dir.join("10.json"),
            br#"{"sessionId":"newer-sess","name":"qa:api","startedAt":2000}"#,
        )
        .unwrap();
        fs::write(
            dir.join("20.json"),
            br#"{"sessionId":"older-sess","name":"qa:old","startedAt":1000}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_in(&dir, &[10, 20]),
            Some(info("newer-sess", Some("qa:api")))
        );

        // Tie on startedAt: deeper PID wins.
        fs::write(
            dir.join("20.json"),
            br#"{"sessionId":"same-time-deeper","startedAt":2000}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_in(&dir, &[10, 20]),
            Some(info("same-time-deeper", None))
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_headless_session_never_wins_over_the_session_of_the_tab() {
        let dir = scratch("helpers");
        fs::write(
            dir.join("10.json"),
            br#"{"sessionId":"parent","kind":"interactive","entrypoint":"cli","startedAt":1000}"#,
        )
        .unwrap();
        // `claude -p` run by a tool, and a program on the SDK.
        fs::write(
            dir.join("20.json"),
            br#"{"sessionId":"child-sdk","kind":"interactive","entrypoint":"sdk-ts","startedAt":2000}"#,
        )
        .unwrap();
        fs::write(
            dir.join("30.json"),
            br#"{"sessionId":"child-p","kind":"interactive","entrypoint":"sdk-cli","startedAt":3000}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_in(&dir, &[10, 20, 30]),
            Some(info("parent", None))
        );
        // Without the parent, no helper is the session of the tab.
        assert_eq!(read_session_in(&dir, &[20, 30]), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// What `ps` says of the start of this process, in the form of `procStart`.
    fn started(utc: bool) -> String {
        let mut ps = std::process::Command::new("/bin/ps");
        ps.args(["-o", "lstart=", "-p", &std::process::id().to_string()])
            .env("LC_ALL", "C");
        if utc {
            ps.env("TZ", "UTC");
        } else {
            ps.env_remove("TZ");
        }
        String::from_utf8(ps.output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    /// The system says 0 when it does not tell the start.
    #[test]
    fn a_start_of_zero_makes_no_file_one_of_an_earlier_process() {
        let dir = claude_folder("zero-start", &[(1, "{}")], &[]);
        let path = dir.join("1.json");
        let old = std::time::Duration::from_secs(1_000_000_000);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(UNIX_EPOCH + old).unwrap();
        for json in [
            r#"{"procStart":"Mon Jan  1 00:00:00 2001"}"#,
            r#"{"startedAt":1000000000001}"#,
            "{}",
        ] {
            let json: Value = serde_json::from_str(json).unwrap();
            assert!(!is_of_before(&path, Some(&json), 0), "{json}");
            // A known start tells them.
            assert!(is_of_before(&path, Some(&json), 1_700_000_000), "{json}");
        }
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_session_file_of_an_earlier_process_with_the_same_pid_is_ignored() {
        let dir = scratch("reused-pid");
        let pid = std::process::id();
        let write = |start: &str| {
            fs::write(
                dir.join(format!("{pid}.json")),
                format!(r#"{{"sessionId":"sess-p","procStart":"{start}"}}"#),
            )
            .unwrap();
        };
        write("Mon Jan  1 00:00:00 2001");
        assert_eq!(for_process_tree_in(pid, &dir), None);
        assert_eq!(
            detect_trees_with(&[pid], &dir, || vec![(pid, 1)]),
            Some(vec![Detection::Gone])
        );
        // Its own start, as Claude writes it, and in local time.
        for start in [started(true), started(false)] {
            write(&start);
            assert_eq!(for_process_tree_in(pid, &dir), Some(info("sess-p", None)));
        }
        // A form that is not understood says nothing against the file.
        write("yesterday");
        assert_eq!(for_process_tree_in(pid, &dir), Some(info("sess-p", None)));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A Claude folder: session files by pid, and transcripts by session id.
    fn claude_folder(label: &str, files: &[(u32, &str)], transcripts: &[&str]) -> PathBuf {
        let root = scratch(label);
        let dir = root.join("sessions");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(root.join("projects/-p")).unwrap();
        for (pid, body) in files {
            fs::write(dir.join(format!("{pid}.json")), body).unwrap();
        }
        for id in transcripts {
            fs::write(root.join(format!("projects/-p/{id}.jsonl")), "{}").unwrap();
        }
        dir
    }

    fn found(id: &str) -> Option<Vec<Detection>> {
        Some(vec![Detection::Found(info(id, None))])
    }

    /// Shell 100 runs Claude 101, which started the background service 110; its
    /// jobs are 111 and 112. Shell 200 runs Claude 201.
    fn daemon_under_the_first_tab() -> Vec<(u32, u32)> {
        vec![
            (100, 1),
            (101, 100),
            (110, 101),
            (111, 110),
            (112, 110),
            (200, 1),
            (201, 200),
        ]
    }

    const JOB_A: &str = r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","startedAt":9}"#;
    const JOB_B: &str = r#"{"sessionId":"bg-b","kind":"bg","jobId":"bbbb","startedAt":8}"#;

    #[test]
    fn a_parked_conversation_is_the_job_it_went_to_whatever_tree_that_is_in() {
        let dir = claude_folder(
            "parked",
            &[
                (101, r#"{"sessionId":"fg-a","parkedJobId":"aaaa"}"#),
                (201, r#"{"sessionId":"fg-b","parkedJobId":"bbbb"}"#),
                (111, JOB_A),
                (112, JOB_B),
            ],
            &["bg-a", "bg-b"],
        );
        transcript(&dir, "fg-a", &[said("user"), moved("fg-a", "bg-a")]);
        transcript(&dir, "fg-b", &[said("user"), moved("fg-b", "bg-b")]);
        assert_eq!(
            detect_trees_with(&[100, 200], &dir, daemon_under_the_first_tab),
            Some(vec![
                Detection::Found(info("bg-a", None)),
                Detection::Found(info("bg-b", None)),
            ])
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_background_job_is_no_tabs_just_because_it_runs_under_it() {
        let dir = claude_folder(
            "not-mine",
            &[(101, r#"{"sessionId":"fg-a","startedAt":1}"#), (111, JOB_A)],
            &["bg-a"],
        );
        assert_eq!(
            detect_trees_with(&[100], &dir, daemon_under_the_first_tab),
            found("fg-a")
        );
        fs::remove_file(dir.join("101.json")).unwrap();
        assert_eq!(
            detect_trees_with(&[100], &dir, daemon_under_the_first_tab),
            Some(vec![Detection::Gone])
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    fn said(who: &str) -> String {
        format!(r#"{{"type":"{who}","message":{{"content":"hi"}}}}"#)
    }

    fn moved(from: &str, to: &str) -> String {
        format!(r#"{{"type":"continued-in","sessionId":"{from}","continuedInSessionId":"{to}"}}"#)
    }

    fn transcript(dir: &Path, id: &str, lines: &[String]) {
        let file = dir
            .parent()
            .unwrap()
            .join(format!("projects/-p/{id}.jsonl"));
        fs::write(file, format!("{}\n", lines.join("\n"))).unwrap();
    }

    /// Shell 100 runs Claude 101, whose file is `fg`.
    fn terminal(dir: &Path) -> Detection {
        detect_trees_with(&[100], dir, daemon_under_the_first_tab)
            .and_then(|mut found| found.pop())
            .unwrap()
    }

    const PARKED: &str = r#"{"sessionId":"fg","parkedJobId":"aaaa"}"#;
    const PLAIN: &str = r#"{"sessionId":"fg"}"#;

    fn is(found: Detection, id: &str) -> bool {
        matches!(found, Detection::Found(info) if info.id == id)
    }

    fn unsure(found: Detection) -> bool {
        matches!(found, Detection::Unsure(_))
    }

    #[test]
    fn the_transcript_says_whether_the_conversation_went_to_a_job() {
        let dir = claude_folder("continued", &[(101, PLAIN), (111, JOB_A)], &["bg-a"]);
        // Moved, also without `parkedJobId`.
        transcript(&dir, "fg", &[said("user"), moved("fg", "bg-a")]);
        assert!(is(terminal(&dir), "bg-a"));
        // The person came back and went on here.
        for who in ["user", "assistant"] {
            transcript(&dir, "fg", &[moved("fg", "bg-a"), said(who)]);
            assert!(is(terminal(&dir), "fg"), "{who}");
        }
        // `/clear` or `/resume` after it: the field stays and is old.
        fs::write(dir.join("101.json"), PARKED).unwrap();
        transcript(&dir, "fg", &[said("user"), said("assistant")]);
        assert!(is(terminal(&dir), "fg"));
        fs::remove_file(dir.parent().unwrap().join("projects/-p/fg.jsonl")).unwrap();
        assert!(is(terminal(&dir), "fg"), "nothing was said here yet");
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_move_that_cannot_be_followed_is_not_guessed() {
        let dir = claude_folder("no-job", &[(101, PARKED), (111, JOB_A)], &["bg-a", "bg-b"]);
        // The field and the transcript name other sessions.
        transcript(&dir, "fg", &[moved("fg", "bg-b")]);
        assert!(unsure(terminal(&dir)), "disagreement");
        // The target has no transcript.
        transcript(&dir, "fg", &[moved("fg", "bg-gone")]);
        fs::remove_file(dir.join("111.json")).unwrap();
        assert!(unsure(terminal(&dir)), "nothing to resume");
        // A job that was stopped has no file, but its conversation is there.
        transcript(&dir, "fg", &[moved("fg", "bg-b")]);
        assert!(is(terminal(&dir), "bg-b"));
        // Fields of another form.
        for line in [
            r#"{"type":"continued-in"}"#,
            r#"{"type":"continued-in","continuedInSessionId":7}"#,
            r#"{"type":"continued-in","continuedInSessionId":"../x"}"#,
        ] {
            transcript(&dir, "fg", &[line.to_owned()]);
            assert!(unsure(terminal(&dir)), "{line}");
        }
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_job_that_moved_on_is_followed_but_not_without_end() {
        let dir = claude_folder("chain", &[(101, PARKED), (111, JOB_A)], &[]);
        transcript(&dir, "fg", &[moved("fg", "bg-a")]);
        for hop in 0..8 {
            let from = if hop == 0 {
                "bg-a".to_owned()
            } else {
                format!("s{hop}")
            };
            transcript(&dir, &from, &[moved(&from, &format!("s{}", hop + 1))]);
        }
        transcript(&dir, "s7", &[said("assistant")]);
        assert!(is(terminal(&dir), "s7"));
        transcript(&dir, "s7", &[moved("s7", "s8")]);
        transcript(&dir, "s8", &[said("assistant")]);
        assert!(unsure(terminal(&dir)), "too long");
        transcript(&dir, "s1", &[moved("s1", "bg-a")]);
        assert!(unsure(terminal(&dir)), "a circle");
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn only_the_end_of_a_transcript_is_read_and_a_half_line_is_ignored() {
        let dir = claude_folder("tail", &[(101, PARKED), (111, JOB_A)], &["bg-a"]);
        let file = dir.parent().unwrap().join("projects/-p/fg.jsonl");
        let half = format!("{}\n{{\"type\":\"us", moved("fg", "bg-a"));
        fs::write(&file, half).unwrap();
        assert!(is(terminal(&dir), "bg-a"));
        let other = format!(
            "{{\"type\":\"progress\",\"data\":\"{}\"}}",
            "x".repeat(1024)
        );
        let mut lines = vec![moved("fg", "bg-a")];
        lines.extend(vec![other; 5 * 1024]);
        transcript(&dir, "fg", &lines);
        assert!(unsure(terminal(&dir)), "beyond what is read");
        fs::write(dir.join("101.json"), PLAIN).unwrap();
        assert!(is(terminal(&dir), "fg"));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// As [`terminal`], where the job 111 was started with `of_job`.
    fn terminal_with(dir: &Path, of_job: &[&str]) -> Detection {
        let of_job: Vec<String> = of_job.iter().map(|a| (*a).to_owned()).collect();
        let args = |pid| {
            if pid == 111 {
                of_job.clone()
            } else {
                Vec::new()
            }
        };
        let names = |pid: u32| (pid == 100).then(|| b"zsh".to_vec());
        detect_trees_with_names(
            &[100],
            &Folder::load(dir),
            daemon_under_the_first_tab,
            args,
            names,
            &mut Transcripts::default(),
        )
        .and_then(|mut found| found.pop())
        .unwrap()
    }

    #[test]
    fn a_job_resumed_from_here_without_a_move_record_is_not_guessed() {
        // As if Claude gave the record of a move another name.
        let dir = claude_folder("renamed", &[(101, PARKED), (111, JOB_A)], &["bg-a"]);
        transcript(
            &dir,
            "fg",
            &[said("user"), r#"{"type":"gone-to"}"#.to_owned()],
        );
        let path = dir.parent().unwrap().join("projects/-p/fg.jsonl");
        let joined = format!("--resume={}", path.display());
        for args in [
            &["claude", "--resume", "fg"][..],
            &["claude", "--resume=fg"],
            &["claude", "-r", path.to_str().unwrap()],
            &["claude", "bg-spare", &joined],
        ] {
            assert!(unsure(terminal_with(&dir, args)), "{args:?}");
        }
        // Made from another conversation: `parkedJobId` is an old one.
        for args in [&["claude", "--resume", "older"][..], &["claude", "fg"], &[]] {
            assert!(is(terminal_with(&dir, args), "fg"), "{args:?}");
        }
        // The record is there and the person went on here after it.
        transcript(&dir, "fg", &[moved("fg", "bg-a"), said("assistant")]);
        assert!(is(terminal_with(&dir, &["claude", "--resume", "fg"]), "fg"));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_session_folder_that_cannot_be_read_says_nothing() {
        let dir = scratch("folder");
        let not_a_folder = dir.join("sessions");
        fs::write(&not_a_folder, "").unwrap();
        assert_eq!(
            detect_trees_with(&[100], &not_a_folder, || vec![(100, 1)]),
            Some(vec![Detection::Unknown])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_file_that_is_no_small_regular_file_is_not_read() {
        let dir = scratch("odd-files");
        let pipe = std::ffi::CString::new(dir.join("101.json").to_str().unwrap()).unwrap();
        // SAFETY: a path that ends in a zero byte.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        fs::write(
            dir.join("201.json"),
            format!(r#"{{"sessionId":"big","pad":"{}"}}"#, "x".repeat(2 << 20)),
        )
        .unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let folder = dir.clone();
        std::thread::spawn(move || {
            let table = || vec![(101, 1), (201, 1)];
            tell.send(detect_trees_with(&[101, 201], &folder, table))
        });
        assert_eq!(
            told.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(Some(vec![Detection::Unknown, Detection::Unknown]))
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_terminal_attached_to_a_job_is_that_job() {
        // `claude attach` and `claude --resume` of a running job write no file.
        let dir = claude_folder("attach", &[(111, JOB_A), (112, JOB_B)], &["bg-a", "bg-b"]);
        let table = || vec![(300, 1), (301, 300), (111, 1), (112, 1)];
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let args = |pid| {
                if pid == 301 {
                    args.clone()
                } else {
                    Vec::new()
                }
            };
            let names = |pid: u32| (pid == 300).then(|| b"zsh".to_vec());
            detect_trees_with_names(
                &[300],
                &Folder::load(&dir),
                table,
                args,
                names,
                &mut Transcripts::default(),
            )
        };
        assert_eq!(run(&["/x/bin/claude", "attach", "aaaa"]), found("bg-a"));
        assert_eq!(run(&["claude", "--resume", "bg-b"]), found("bg-b"));
        assert_eq!(run(&["claude", "--resume=bg-b"]), found("bg-b"));
        for unsure in [
            &["claude", "attach", "a name"][..],
            &["claude", "--resume", "not-running"],
        ] {
            assert!(matches!(
                run(unsure).as_deref(),
                Some([Detection::Unsure(_)])
            ));
        }
        for other in [
            &["vim", "attach", "aaaa"][..],
            &["claude", "bg-pty-host", "--", "claude", "--resume", "bg-a"],
        ] {
            assert_eq!(run(other), Some(vec![Detection::Gone]));
        }
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_arguments_of_a_running_process_are_read() {
        let args = process_args(std::process::id());
        assert_eq!(args, std::env::args().collect::<Vec<_>>());
        assert!(process_args(0).is_empty());
    }

    #[test]
    fn descendants_bfs_orders_shallow_to_deep_and_handles_cycles() {
        let edges = vec![
            (10, 1),
            (20, 10),
            (21, 10),
            (30, 20),
            (40, 999), // unrelated
            (10, 30),  // synthetic cycle
        ];
        assert_eq!(descendants_bfs(10, &edges), vec![10, 20, 21, 30]);
        assert!(descendants_bfs(0, &edges).is_empty());
    }

    #[test]
    fn for_process_tree_in_finds_current_process_session() {
        let dir = scratch("self-pid");
        let pid = std::process::id();
        fs::write(
            dir.join(format!("{pid}.json")),
            br#"{"sessionId":"self-session-uuid-1234","name":"qa:console"}"#,
        )
        .unwrap();

        assert_eq!(
            for_process_tree_in(pid, &dir),
            Some(info("self-session-uuid-1234", Some("qa:console")))
        );
        assert_eq!(for_process_tree_in(0, &dir), None);

        fs::remove_dir_all(&dir).unwrap();
    }

    /// No Mac gives a process an id this high: it is free when the files are
    /// read, and the test says what has it when the table is read.
    const SHELL: u32 = 300_100;
    const TERMINAL: u32 = 300_101;
    const COMMAND: u32 = 300_102;
    const HELPER: u32 = 300_103;
    const JOB: u32 = 300_111;
    /// A second in 2023, and one long after it.
    const THEN: i64 = 1_700_000_000;
    const LATER: i64 = 1_800_000_000;

    /// `procStart` of a process that started at `second`.
    fn written_at(second: i64) -> String {
        crate::old_install::ps_time(u64::try_from(second).unwrap() * 1_000_000)
    }

    /// The session files of one terminal, loaded while its id is free.
    fn loaded_while_free(label: &str, body: &str) -> (PathBuf, Folder) {
        let dir = claude_folder(label, &[(TERMINAL, body)], &[]);
        let folder = Folder::load(&dir);
        (dir, folder)
    }

    /// The shell runs the terminal, which runs all others of `under`.
    fn look(folder: &Folder, under: &[u32]) -> (Option<Vec<Detection>>, Option<ClaudeSessionInfo>) {
        let mut table = vec![(SHELL, 1), (TERMINAL, SHELL)];
        table.extend(under.iter().map(|pid| (*pid, TERMINAL)));
        let names = |pid: u32| (pid == SHELL).then(|| b"zsh".to_vec());
        let found = detect_trees_with_names(
            &[SHELL],
            folder,
            || table.to_vec(),
            |_| Vec::new(),
            names,
            &mut Transcripts::default(),
        );
        set_test_process_names(Some(HashMap::from([(SHELL, b"zsh".to_vec())])));
        let shown = shown_under(folder, SHELL, &table);
        set_test_process_names(None);
        (found, shown)
    }

    fn unknown() -> (Option<Vec<Detection>>, Option<ClaudeSessionInfo>) {
        (Some(vec![Detection::Unknown]), None)
    }

    #[test]
    fn a_process_that_got_the_id_after_the_files_were_read_takes_no_conversation() {
        // A killed Claude left the file. Its id is free when the files are
        // read, and a command of the tab has it when the table is read.
        let by_start = format!(
            r#"{{"sessionId":"old","procStart":"{}"}}"#,
            written_at(THEN)
        );
        // Without `procStart`: from before the start of the Mac.
        let by_age = r#"{"sessionId":"old","startedAt":1000000000001}"#;
        for (label, body) in [("race-start", by_start.as_str()), ("race-age", by_age)] {
            let (dir, mut folder) = loaded_while_free(label, body);
            folder.starts = Arc::new(|_| Some(LATER));
            assert_eq!(look(&folder, &[]), unknown(), "{body}");
            fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn a_process_that_cannot_be_asked_gives_no_conversation() {
        let body = r#"{"sessionId":"old","parkedJobId":"gone"}"#;
        let (dir, mut folder) = loaded_while_free("race-unasked", body);
        folder.starts = Arc::new(|_| None);
        assert_eq!(look(&folder, &[]), unknown());
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_start_of_zero_is_a_process_that_cannot_be_asked() {
        // The file has no `procStart`, so any known start would fit it.
        let (dir, mut folder) = loaded_while_free("race-zero", r#"{"sessionId":"old"}"#);
        folder.starts = starts_of(|_| Some(THEN));
        assert_ne!(look(&folder, &[]), unknown());
        folder.starts = starts_of(|_| Some(0));
        assert_eq!(look(&folder, &[]), unknown());
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_ended_process_that_is_still_in_the_table_gives_no_conversation() {
        // Asked as outside of tests.
        let mut ended = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = ended.id();
        ended.wait().unwrap();
        let dir = claude_folder("race-ended", &[(pid, r#"{"sessionId":"old"}"#)], &[]);
        let mut folder = Folder::load(&dir);
        folder.starts = Arc::new(process_start);
        let found = detect_trees_in(
            &[pid],
            &folder,
            || vec![(pid, 1)],
            |_| Vec::new(),
            &mut Transcripts::default(),
        );
        assert_eq!(found, Some(vec![Detection::Unknown]));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_process_that_wrote_the_file_keeps_its_conversation() {
        let body = format!(
            r#"{{"sessionId":"own","procStart":"{}"}}"#,
            written_at(THEN)
        );
        let (dir, mut folder) = loaded_while_free("race-own", &body);
        folder.starts = Arc::new(|_| Some(THEN));
        let own = info("own", None);
        assert_eq!(
            look(&folder, &[]),
            (Some(vec![Detection::Found(own.clone())]), Some(own))
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn only_the_terminal_of_the_tab_is_asked_again_and_its_job_is_found() {
        let dir = claude_folder(
            "race-job",
            &[
                (TERMINAL, r#"{"sessionId":"fg-a","parkedJobId":"aaaa"}"#),
                (
                    JOB,
                    r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","name":"job"}"#,
                ),
                (HELPER, r#"{"sessionId":"p","entrypoint":"sdk-cli"}"#),
            ],
            &["bg-a"],
        );
        transcript(
            dir.as_path(),
            "fg-a",
            &[said("user"), moved("fg-a", "bg-a")],
        );
        let mut folder = Folder::load(&dir);
        folder.starts = Arc::new(|pid| (pid == TERMINAL).then_some(THEN));
        let job = info("bg-a", Some("job"));
        assert_eq!(
            look(&folder, &[HELPER, JOB]),
            (Some(vec![Detection::Found(job.clone())]), Some(job))
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_conversation_that_moved_is_not_followed_for_another_process() {
        let dir = claude_folder(
            "race-moved",
            &[(TERMINAL, r#"{"sessionId":"fg-a"}"#), (JOB, JOB_A)],
            &["bg-a"],
        );
        // One that can be followed, and one that cannot be told.
        for last in [moved("fg-a", "bg-a"), r#"{"type":"continued-in"}"#.into()] {
            transcript(&dir, "fg-a", &[said("user"), last]);
            let mut folder = Folder::load(&dir);
            assert_ne!(look(&folder, &[]), unknown());
            folder.starts = Arc::new(|_| None);
            assert_eq!(look(&folder, &[]), unknown());
        }
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_doubt_about_the_newest_file_does_not_give_an_older_one() {
        let old = format!(
            r#"{{"sessionId":"old","startedAt":2,"procStart":"{}"}}"#,
            written_at(THEN)
        );
        let own = r#"{"sessionId":"own","startedAt":1}"#;
        let dir = claude_folder("race-two", &[(TERMINAL, own), (COMMAND, &old)], &[]);
        let mut folder = Folder::load(&dir);
        folder.starts = Arc::new(|_| Some(LATER));
        assert_eq!(look(&folder, &[COMMAND]), unknown());
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_look_at_this_mac_reads_one_table_and_asks_one_process_again() {
        // This process is the shell and has a file, and so has its child.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let (own, helper) = (std::process::id(), child.id());
        let dir = claude_folder(
            "one-table",
            &[
                (own, r#"{"sessionId":"own"}"#),
                (helper, r#"{"sessionId":"p","entrypoint":"sdk-cli"}"#),
            ],
            &[],
        );
        let tables = || counted::TABLES.with(std::cell::Cell::get);
        let mut folder = Folder::load(&dir);
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        folder.starts = Arc::new(move |pid| {
            seen.lock().unwrap().push(pid);
            process_start(pid)
        });
        let before = tables();
        let found = detect_trees_in(
            &[own],
            &folder,
            list_pid_ppid,
            |_| Vec::new(),
            &mut Transcripts::default(),
        );
        let (read, asked) = (tables() - before, asked.lock().unwrap().clone());
        let before = tables();
        let again = for_process_tree_in(own, &dir);
        let read_again = tables() - before;
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found, self::found("own"));
        assert_eq!((read, asked), (1, vec![own]));
        assert_eq!((again, read_again), (Some(info("own", None)), 1));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_guard_of_a_resume_still_takes_a_doubtful_terminal_as_one() {
        // It has no table of a tab: a terminal in doubt stays in doubt.
        let (dir, mut folder) = loaded_while_free("race-guard", r#"{"sessionId":"fg"}"#);
        transcript(
            dir.as_path(),
            "fg",
            &[r#"{"type":"continued-in"}"#.to_owned()],
        );
        folder.starts = Arc::new(|_| None);
        assert!(folder.unsure(TERMINAL, &|_| Vec::new(), &mut Transcripts::default()));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn detect_trees_one_walk_gives_each_shell_its_own_session() {
        let dir = scratch("trees-own");
        fs::write(
            dir.join("101.json"),
            br#"{"sessionId":"sess-a","name":"alpha"}"#,
        )
        .unwrap();
        fs::write(dir.join("201.json"), br#"{"sessionId":"sess-b"}"#).unwrap();
        let walks = std::cell::Cell::new(0);
        let table = || {
            walks.set(walks.get() + 1);
            vec![(100, 1), (101, 100), (200, 1), (201, 200)]
        };
        assert_eq!(
            detect_trees_with(&[100, 200], &dir, table),
            Some(vec![
                Detection::Found(info("sess-a", Some("alpha"))),
                Detection::Found(info("sess-b", None)),
            ])
        );
        assert_eq!(walks.get(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detect_trees_without_session_files_walks_nothing() {
        let dir = scratch("trees-none");
        let walks = std::cell::Cell::new(0);
        let table = || {
            walks.set(walks.get() + 1);
            vec![(100, 1)]
        };
        assert_eq!(
            detect_trees_with(&[100], &dir, table),
            Some(vec![Detection::Gone])
        );
        assert_eq!(walks.get(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detect_trees_reports_gone_for_a_bare_shell_and_unknown_for_an_unreadable_file() {
        let dir = scratch("trees-states");
        fs::write(dir.join("301.json"), b"{not json").unwrap();
        let table = || vec![(250, 1), (301, 250), (260, 1)];
        assert_eq!(
            detect_trees_with(&[250, 260], &dir, table),
            Some(vec![Detection::Unknown, Detection::Gone])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detect_trees_treats_an_unknown_shell_pid_as_unknown() {
        let dir = scratch("trees-zero");
        fs::write(dir.join("100.json"), br#"{"sessionId":"sess-z"}"#).unwrap();
        let table = || vec![(100, 1)];
        assert_eq!(
            detect_trees_with(&[0], &dir, table),
            Some(vec![Detection::Unknown])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detect_trees_with_an_empty_process_table_knows_nothing() {
        let dir = scratch("trees-empty-table");
        fs::write(dir.join("100.json"), br#"{"sessionId":"sess-e"}"#).unwrap();
        let table = Vec::new;
        assert_eq!(detect_trees_with(&[100], &dir, table), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transcript_extraction_handles_exact_id_large_tail_ask_user_and_edge_cases() {
        let dir = scratch("transcript-cov");
        let cwd = Path::new("/tmp/rusterm-proj-cov");
        let proj_dir = dir.join(encode_project_dir(cwd));
        fs::create_dir_all(&proj_dir).unwrap();

        // Empty file returns None.
        let empty = proj_dir.join("empty.jsonl");
        fs::write(&empty, b"").unwrap();
        assert!(extract_latest_assistant_turn_from_file(&empty).is_none());

        // Exact `<session_id>.jsonl` with AskUserQuestion tool_use block, blank lines, and bad JSON.
        let exact = proj_dir.join("sess-exact-123.jsonl");
        fs::write(
            &exact,
            concat!(
                "\nnot-json\n",
                r#"{"type":"user","message":{"content":"hi"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"AskUserQuestion"},{"type":"text","text":"Which one?"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        let turn = find_latest_assistant_turn_for_session(&dir, cwd, Some("sess-exact-123"))
            .expect("exact transcript turn");
        assert!(turn.used_ask_user_question);
        assert_eq!(turn.text, "Which one?");

        // Large file (> 256 KiB) where assistant record is near the front so tail seek expands window.
        let big = proj_dir.join("sess-big-456.jsonl");
        let mut content = String::new();
        content.push_str(r#"{"type":"assistant","message":{"content":"early string content"}}"#);
        content.push('\n');
        let filler = format!("{}\n", r#"{"type":"progress","data":"xxxxxxxxxx"}"#);
        while content.len() < 300_000 {
            content.push_str(&filler);
        }
        fs::write(&big, &content).unwrap();
        let big_turn = find_latest_assistant_turn_for_session(&dir, cwd, Some("sess-big-456"))
            .expect("expanded window turn");
        assert_eq!(big_turn.text, "early string content");
        assert!(!big_turn.used_ask_user_question);

        // `find_latest_assistant_turn` with non-existent cwd returns None cleanly.
        assert!(find_latest_assistant_turn(Path::new("/nonexistent-rusterm-dir-xyz")).is_none());

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
#[path = "claude_session_list_tests.rs"]
mod list_tests;

#[cfg(test)]
#[path = "claude_session_inner_tests.rs"]
mod inner_tests;
