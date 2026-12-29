//! Which conversation the `agy` in front of a tab has: the
//! `presence/<id>.lock` that its process holds open (`docs/agy.md`). Only the
//! names of open files are read, and nothing is written.

use std::ffi::{c_int, OsString};
use std::mem::{size_of, size_of_val};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::other_agent::is_agy_id;

/// The names of the process. The second is what the `agy` of Homebrew starts.
pub(crate) const NAMES: &[&[u8]] = &[b"agy", b"antigravity"];

#[derive(Clone, Debug)]
pub(crate) struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub group: u32,
    /// When it started, so that a reused pid is another process.
    pub born: u64,
    pub name: Vec<u8>,
}

/// The processes on the terminal of a shell.
pub(crate) struct Terminal {
    /// The process group in the foreground.
    pub front: u32,
    pub all: Vec<Process>,
}

/// What is asked of the system.
pub(crate) trait Processes {
    /// `None` when it cannot be told, as for a shell that has ended.
    fn terminal(&self, shell: u32) -> Option<Terminal>;
    fn open_files(&self, pid: u32) -> Option<Vec<PathBuf>>;
    /// The arguments that it was started with.
    fn args(&self, _pid: u32) -> Vec<String> {
        Vec::new()
    }
}

/// What is known of the `agy` of a tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Look {
    /// Nothing was told yet: the tab keeps what it has.
    #[default]
    Unknown,
    /// No `agy` is on the terminal: a conversation of one has ended.
    Gone,
    /// Another `agy` than the one that had it is in front, with none yet.
    Fresh,
    /// An `agy` is in front with no conversation, and none was known before.
    Running,
    /// The one that had this conversation is stopped, after another one came
    /// and went.
    Stopped(String),
    Conversation(String),
}

/// What the looks at one tab have said.
#[derive(Clone, Debug, Default)]
pub(crate) struct Seen {
    pub look: Look,
    /// The tab came back to the window with the id of a conversation: that no
    /// `agy` is there is news also when none was seen.
    pub held: bool,
    /// Since when the line that starts an `agy` is typed, and none was seen.
    typed: Option<Instant>,
    /// Counts those lines: a look that began before one is of no use.
    lines: u64,
    /// The process that the id was read from, and the id.
    from: Option<(u32, u64, String)>,
    /// Since when no `agy` is on the terminal.
    gone_since: Option<Instant>,
    /// An `agy` is on the terminal, in front or not.
    there: bool,
    /// The `agy` in front holds no lock, and was started without a server.
    unsent: bool,
}

/// How long none must be there before its conversation has ended. A stop ends
/// `agy` a moment before its shell, and that is no end of the conversation.
const GONE_AFTER: Duration = Duration::from_secs(2);

/// How long a typed line may take until its `agy` is on the terminal.
const COMES_WITHIN: Duration = Duration::from_secs(30);

/// Shared by the thread that looks and the window.
pub(crate) type Slot = Arc<Mutex<Seen>>;

/// What a tab took last of the scan: the look, and the program that reports.
pub(crate) type Taken = (Look, Option<String>);

/// Whether there is something new for the tab. It is then kept in `taken`.
pub(crate) fn is_news(taken: &mut Taken, look: &Look, app: Option<&str>) -> bool {
    let new = taken.0 != *look || taken.1.as_deref() != app;
    if new {
        *taken = (look.clone(), app.map(str::to_owned));
    }
    new
}

impl Seen {
    /// The line that starts an `agy` goes to the tab at `now`: what was seen
    /// before is of no use any more.
    pub(crate) fn typed(&mut self, now: Instant) {
        *self = Self {
            held: true,
            typed: Some(now),
            lines: self.lines + 1,
            ..Self::default()
        };
    }

    /// Writes back what a look at a copy of the slot found. Returns whether it
    /// was taken.
    pub(crate) fn keep(&mut self, looked: Seen) -> bool {
        if looked.lines != self.lines {
            return false;
        }
        let held = self.held;
        *self = looked;
        self.held |= held;
        true
    }

    /// Whether the `agy` in front is known to have no conversation yet.
    /// Only in the mode that was measured: with a shared server another
    /// process may hold the conversation.
    pub(crate) fn nothing_sent(&self) -> bool {
        self.unsent && matches!(self.look, Look::Running | Look::Fresh)
    }

    #[cfg(test)]
    pub(crate) fn set_nothing_sent(&mut self) {
        (self.look, self.unsent) = (Look::Running, true);
    }

    /// Whether an `agy` is on the terminal, in front or not.
    pub(crate) fn agy_there(&self) -> bool {
        self.there
    }

    /// Looks at the terminal of `shell`. What cannot be told changes nothing.
    /// Returns whether the window has to hear of it.
    pub(crate) fn see(&mut self, shell: u32, system: &dyn Processes, data: &Path) -> bool {
        self.see_at(Instant::now(), shell, system, data)
    }

    /// As [`Self::see`], at the time `now`.
    pub(crate) fn see_at(
        &mut self,
        now: Instant,
        shell: u32,
        system: &dyn Processes,
        data: &Path,
    ) -> bool {
        let Some(next) = self.next(now, shell, system, data) else {
            return false;
        };
        let changed = self.look != next;
        // That there is none where none was seen changes no tab.
        let idle = self.look == Look::Unknown && next == Look::Gone && !self.held;
        self.look = next;
        changed && !idle
    }

    fn next(
        &mut self,
        now: Instant,
        shell: u32,
        system: &dyn Processes,
        data: &Path,
    ) -> Option<Look> {
        let terminal = system.terminal(shell)?;
        self.unsent = false;
        let agys: Vec<&Process> = terminal.all.iter().filter(|p| is_agy(p)).collect();
        self.there = !agys.is_empty();
        if agys.is_empty() {
            let coming = |at| now.saturating_duration_since(at) < COMES_WITHIN;
            if self.typed.is_some_and(coming) {
                return None;
            }
            let since = *self.gone_since.get_or_insert(now);
            if now.saturating_duration_since(since) < GONE_AFTER {
                return None;
            }
            self.from = None;
            return Some(Look::Gone);
        }
        self.gone_since = None;
        self.typed = None;
        // Stopped ones, and those in the background, keep what they had. So
        // does one below another `agy`, which is not the one of the tab.
        let below = |p: &&Process| agys.iter().any(|a| is_below(&terminal.all, p, a.pid));
        let mut front = agys
            .iter()
            .filter(|p| p.group == terminal.front && !below(p));
        let (Some(top), None) = (front.next(), front.next()) else {
            return self.stopped(&agys);
        };
        let (holder, mut ids) = locks(top, &agys, system, data)?;
        self.unsent = ids.is_empty() && system.args(top.pid).iter().any(|a| a == "--no-server");
        let same = |process: &Process| {
            let from = self.from.as_ref();
            from.is_some_and(|(pid, born, _)| (*pid, *born) == (process.pid, process.born))
        };
        if ids.len() == 1 {
            let id = ids.pop()?;
            self.from = Some((holder.pid, holder.born, id.clone()));
            return Some(Look::Conversation(id));
        }
        if ids.is_empty() && self.from.is_none() {
            return Some(Look::Running);
        }
        // No single id. Of the process that had it, or of one that may hold
        // the same, it is kept.
        let other = self.from.is_some() && !same(holder) && !same(top);
        let held = self
            .from
            .as_ref()
            .is_some_and(|(_, _, id)| ids.contains(id));
        (other && !held).then_some(Look::Fresh)
    }

    /// With no `agy` in front: one that another one replaced, and that is
    /// still there, has its conversation again.
    fn stopped(&self, agys: &[&Process]) -> Option<Look> {
        let replaced = matches!(self.look, Look::Fresh | Look::Stopped(_));
        let (pid, born, id) = self.from.as_ref().filter(|_| replaced)?;
        agys.iter()
            .any(|a| (a.pid, a.born) == (*pid, *born))
            .then(|| Look::Stopped(id.clone()))
    }
}

fn is_agy(process: &Process) -> bool {
    NAMES.contains(&process.name.as_slice())
}

/// Whether `process` descends from `ancestor`.
fn is_below(all: &[Process], process: &Process, ancestor: u32) -> bool {
    let mut at = process.ppid;
    for _ in 0..all.len() {
        if at == ancestor {
            return true;
        }
        let Some(parent) = all.iter().find(|p| p.pid == at) else {
            return false;
        };
        at = parent.ppid;
    }
    false
}

/// The conversations that `top` holds, or else the `agy` that it started
/// itself: the `agy` of Homebrew starts `antigravity`. What the agent runs
/// comes through a shell, and is not looked at.
fn locks<'a>(
    top: &'a Process,
    agys: &[&'a Process],
    system: &dyn Processes,
    data: &Path,
) -> Option<(&'a Process, Vec<String>)> {
    let presence = data.join("presence");
    let mut at = top;
    for _ in 0..=agys.len() {
        let mut ids: Vec<String> = system
            .open_files(at.pid)?
            .iter()
            .filter(|path| path.parent() == Some(&presence))
            .filter_map(|path| path.file_name()?.to_str()?.strip_suffix(".lock"))
            .filter(|id| is_agy_id(id))
            .map(str::to_owned)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let mut started = agys.iter().filter(|p| p.ppid == at.pid);
        match (ids.is_empty(), started.next(), started.next()) {
            (true, Some(next), None) => at = next,
            _ => return Some((at, ids)),
        }
    }
    None
}

/// `~/.gemini/antigravity-cli`, as `agy` keeps it.
pub(crate) fn default_data_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".gemini/antigravity-cli"))
}

/// Lists open vnode file paths (names only, no file-body reads) for a single PID.
pub(crate) fn open_files_for_pid(pid: u32) -> Option<Vec<PathBuf>> {
    Mac.open_files(pid)
}

/// The processes of this Mac.
pub(crate) struct Mac;

impl Processes for Mac {
    fn args(&self, pid: u32) -> Vec<String> {
        crate::claude_session::process_args(pid)
    }

    fn terminal(&self, shell: u32) -> Option<Terminal> {
        let shell = c_int::try_from(shell).ok()?;
        let info = bsd_info(shell)?;
        // The shell of a tab leads its session. A process that took the pid of
        // one that has ended mostly does not.
        // SAFETY: a plain system call.
        if unsafe { libc::getsid(shell) } != shell || info.e_tdev == 0 {
            return None;
        }
        let mut pids = [0 as libc::pid_t; 1024];
        // SAFETY: the size given is that of the buffer.
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_TTY_ONLY,
                info.e_tdev,
                pids.as_mut_ptr().cast(),
                size_of_val(&pids) as c_int,
            )
        };
        let count = usize::try_from(bytes).ok()? / size_of::<libc::pid_t>();
        let all: Vec<Process> = pids[..count.min(pids.len())]
            .iter()
            .filter_map(|&pid| bsd_info(pid))
            .filter(|info| info.pbi_status != libc::SZOMB)
            .map(|info| Process {
                pid: info.pbi_pid,
                ppid: info.pbi_ppid,
                group: info.pbi_pgid,
                born: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
                name: name_of(&info),
            })
            .collect();
        // The shell is on its own terminal: without it the list is not one.
        all.iter()
            .any(|p| p.pid == info.pbi_pid)
            .then_some(Terminal {
                front: info.e_tpgid,
                all,
            })
    }

    fn open_files(&self, pid: u32) -> Option<Vec<PathBuf>> {
        let pid = c_int::try_from(pid).ok()?;
        let entry = size_of::<Fd>();
        // SAFETY: a null buffer asks only for the byte count of the list.
        let need = unsafe { libc::proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        let need = usize::try_from(need).ok().filter(|&n| n > 0)?;
        // Room for some more that are opened meanwhile.
        let mut fds = vec![Fd::default(); (need / entry + 32).min(MOST_FDS)];
        // SAFETY: the size given is that of the buffer.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (fds.len() * entry) as c_int,
            )
        };
        let count = usize::try_from(got).ok().filter(|&n| n > 0)? / entry;
        let files = fds.iter().take(count);
        Some(
            files
                .filter(|fd| fd.kind == PROX_FDTYPE_VNODE)
                .filter_map(|fd| path_of(pid, fd.fd))
                .collect(),
        )
    }
}

const PROC_TTY_ONLY: u32 = 3;
const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDFDVNODEPATHINFO: c_int = 2;
const PROX_FDTYPE_VNODE: u32 = 1;
const MOST_FDS: usize = 65_536;

/// `struct proc_fdinfo` of `<sys/proc_info.h>`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Fd {
    fd: i32,
    kind: u32,
}

/// `struct vnode_fdinfowithpath`; `libc` does not have its first part.
#[repr(C)]
struct FdPath {
    file: [u64; 3],
    vnode: libc::vnode_info_path,
}

fn path_of(pid: c_int, fd: i32) -> Option<PathBuf> {
    // SAFETY: a plain struct that the call fills, with its size.
    let info = unsafe {
        let mut info: FdPath = std::mem::zeroed();
        let size = size_of_val(&info) as c_int;
        let read = libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            (&raw mut info).cast(),
            size,
        );
        (read == size).then_some(info)
    }?;
    let letters = info.vnode.vip_path.iter().flatten();
    let bytes: Vec<u8> = letters.take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

fn bsd_info(pid: c_int) -> Option<libc::proc_bsdinfo> {
    // SAFETY: a plain struct that the call fills, with its size.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = size_of_val(&info) as c_int;
        let at = (&raw mut info).cast();
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, at, size);
        (read == size).then_some(info)
    }
}

fn name_of(info: &libc::proc_bsdinfo) -> Vec<u8> {
    let long = info.pbi_name.first().is_some_and(|&c| c != 0);
    let letters: &[libc::c_char] = if long { &info.pbi_name } else { &info.pbi_comm };
    let letters = letters.iter().take_while(|&&c| c != 0);
    letters.map(|&c| c as u8).collect()
}

#[cfg(test)]
#[path = "agy_scan_tests.rs"]
mod tests;
