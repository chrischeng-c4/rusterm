//! The macOS side: open a PTY, start the program in it, and wait for events
//! with kqueue.

use super::status::{Look, Member};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use super::{Size, SpawnOptions};

/// `openpty` cannot set close-on-exec atomically, so spawns go one at a time.
/// Without this, one terminal's program can inherit another terminal's PTY.
static SPAWN: Mutex<()> = Mutex::new(());

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn winsize(size: Size) -> libc::winsize {
    libc::winsize {
        ws_row: size.rows,
        ws_col: size.columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// Set the size of the PTY. The kernel sends SIGWINCH to the foreground job.
pub(super) fn set_size(master: &File, size: Size) -> io::Result<()> {
    let size = winsize(size);
    // SAFETY: the fd is open and TIOCSWINSZ reads one `winsize`.
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) })?;
    Ok(())
}

fn open(size: Size) -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = winsize(size);
    // SAFETY: both out pointers are valid, and null name and termios are allowed.
    check(unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    })?;
    // SAFETY: openpty returned two new fds that nothing else owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: the fd is open.
        check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    // SAFETY: as above.
    unsafe {
        let flags = check(libc::fcntl(master.as_raw_fd(), libc::F_GETFL))?;
        check(libc::fcntl(
            master.as_raw_fd(),
            libc::F_SETFL,
            flags | libc::O_NONBLOCK,
        ))?;
        // Make line editing in cooked mode delete whole UTF-8 characters.
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave.as_raw_fd(), &mut termios) == 0 {
            termios.c_iflag |= libc::IUTF8;
            libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &termios);
        }
    }
    Ok((master, slave))
}

fn command(options: &SpawnOptions) -> Command {
    let mut command = Command::new(&options.program);
    command.args(&options.args).current_dir(&options.cwd);
    if options.inherit_env {
        // These describe the terminal rusterm itself was started from.
        for name in ["COLUMNS", "LINES", "TERMCAP", "TMUX", "TMUX_PANE", "STY"] {
            command.env_remove(name);
        }
    } else {
        command.env_clear();
    }
    command
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("TERM_PROGRAM", crate::names::CLI)
        .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"))
        // `LC_*` can be passed over ssh with `SendEnv`.
        .env("LC_TERMINAL", crate::names::CLI)
        .env("LC_TERMINAL_VERSION", env!("CARGO_PKG_VERSION"))
        // The inherited one names the folder rusterm was started in.
        .env("PWD", &options.cwd);
    // The Hive preview launcher sets this for itself alone: a Rusterm started
    // from one of its tabs must use its own data folder.
    command.env_remove(crate::names::var!("HIVE_PREVIEW"));
    for name in &options.env_remove {
        command.env_remove(name);
    }
    // An app started from Finder has no locale, and then programs do not
    // treat the text as UTF-8.
    let has_locale = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|&name| {
        let given = options.env.iter().any(|(key, _)| key == name);
        let inherited =
            options.inherit_env && std::env::var_os(name).is_some_and(|v: OsString| !v.is_empty());
        given || inherited
    });
    if !has_locale {
        command.env("LC_CTYPE", "UTF-8");
    }
    if let Some((_, mode)) = options
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == crate::names::var!("AUTH_SOURCE"))
    {
        command.env_remove("CLAUDE_CONFIG_DIR");
        if mode != "native" {
            for k in crate::auth::inherited_conflicts() {
                command.env_remove(k);
            }
        }
    }
    command.envs(options.env.iter().map(|(key, value)| (key, value)));
    command
}

/// Start the program as the leader of a new session whose controlling
/// terminal is a new PTY. Returns both sides of it.
///
/// Keep the slave side open until the program's output is read. When the last
/// holder of that side closes it, macOS can drop what is still in the PTY, so
/// a program that prints and ends at once would lose its output.
pub(super) fn spawn(options: &SpawnOptions, size: Size) -> io::Result<(File, File, Process)> {
    let _one_at_a_time = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    let (master, slave) = open(size)?;
    let slave_fd: RawFd = slave.as_raw_fd();
    let mut command = command(options);
    #[cfg(test)]
    crate::home::check(&options.program, options.inherit_env, command.get_envs());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the closure only makes async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            // setsid, TIOCSCTTY and dup2 onto stdin, stdout and stderr.
            check(libc::login_tty(slave_fd))?;
            Ok(())
        });
    }
    crate::open_files::restore(&mut command);
    let child = command.spawn()?;
    Ok((File::from(master), File::from(slave), Process::new(child)))
}

/// The program rusterm started. It leads its own session and process group.
/// Dropping it before it was reaped kills and reaps it.
pub(super) struct Process {
    child: Child,
    reaped: bool,
}

impl Process {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    pub(super) fn id(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    pub(super) fn is_reaped(&self) -> bool {
        self.reaped
    }

    /// Whether the program is running or waits to be reaped by us. If not,
    /// something else reaped it (`SIGCHLD` ignored, or a `wait` for any
    /// child), and its id may name another process from now on.
    pub(super) fn is_ours(&mut self) -> bool {
        while !self.reaped {
            // SAFETY: siginfo is plain data, and WNOWAIT leaves the child as
            // it is.
            let found = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(
                    libc::P_PID,
                    self.id() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if found == 0 {
                return true;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                self.reaped = true;
            }
        }
        false
    }

    /// Reap the program if it has ended. True when there is nothing left to
    /// wait for, also when something else reaped it.
    pub(super) fn try_reap(&mut self) -> bool {
        self.reaped = !matches!(self.child.try_wait(), Ok(None));
        self.reaped
    }

    /// Wait for a program that is known to be ending, and reap it.
    pub(super) fn reap(&mut self) -> io::Result<std::process::ExitStatus> {
        let status = self.child.wait();
        self.reaped = true;
        status
    }

    /// The process group in the foreground of the terminal, when it is not
    /// the program's own and belongs to its session. A shell puts each job in
    /// a group of its own.
    pub(super) fn foreground_job(&self, master: &File) -> Option<libc::pid_t> {
        job_in_front(master, self.id())
    }

    /// Whether a member of the group is in the program's session. The group's
    /// leader may have ended, so every member is asked.
    pub(super) fn has_group(&self, group: libc::pid_t) -> bool {
        !group_of(self.id(), group).is_empty()
    }

    /// Signal the program's process group, if the program is still ours.
    /// Until it is reaped the group id cannot belong to anything else.
    pub(super) fn signal(&mut self, signal: libc::c_int) {
        if self.is_ours() {
            signal_group(self.id(), signal);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.is_ours() {
            self.signal(libc::SIGKILL);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The process group in the foreground of the terminal of the session
/// `session`, when it is not the session's first one.
pub(super) fn job_in_front(master: &File, session: libc::pid_t) -> Option<libc::pid_t> {
    // SAFETY: a plain call on an open fd.
    let group = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
    (group != session && !group_of(session, group).is_empty()).then_some(group)
}

/// The processes of `group` that are in the session `session`.
fn group_of(session: libc::pid_t, group: libc::pid_t) -> Vec<libc::pid_t> {
    if group <= 1 {
        return Vec::new();
    }
    let mut members = [0 as libc::pid_t; 256];
    // SAFETY: the size given is that of the buffer.
    let count = unsafe {
        libc::proc_listpgrppids(
            group,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as libc::c_int,
        )
    };
    let count = usize::try_from(count).unwrap_or(0).min(members.len());
    members[..count]
        .iter()
        .copied()
        // SAFETY: a plain system call.
        .filter(|&member| member > 0 && unsafe { libc::getsid(member) } == session)
        .collect()
}

/// The jobs of one terminal, asked of the system.
pub(super) struct Jobs<'a> {
    pub master: &'a File,
    pub session: libc::pid_t,
}

impl Look for Jobs<'_> {
    fn group(&self) -> libc::pid_t {
        // SAFETY: a plain call on an open fd.
        unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) }
    }

    fn there(&self, job: libc::pid_t) -> bool {
        !group_of(self.session, job).is_empty()
    }

    fn members(&self, job: libc::pid_t) -> Vec<Member> {
        let mut all = Vec::new();
        for pid in group_of(self.session, job) {
            match bsd_info(pid) {
                Some(info) => all.push(Member {
                    pid,
                    born: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
                    stopped: info.pbi_status == libc::SSTOP,
                }),
                // The leader is here and of another user, as with `sudo`:
                // nothing is known of the job. Another such process is
                // skipped: a program runs `ps` for a moment. One that has
                // ended just now is in no session.
                // SAFETY: a plain system call.
                None if pid == job && unsafe { libc::getsid(pid) } == self.session => {
                    return Vec::new()
                }
                None => {}
            }
        }
        all
    }

    /// Whether one of its standard streams is its controlling terminal.
    fn holds_terminal(&self, pid: libc::pid_t) -> bool {
        /// `struct vnode_fdinfo` of `<sys/proc_info.h>`, which `libc` has
        /// without its first part.
        #[repr(C)]
        struct VnodeFd {
            file: [u64; 3],
            vnode: libc::vnode_info,
        }
        /// The same header; `libc` does not have it.
        const PROC_PIDFDVNODEINFO: libc::c_int = 1;
        let Some(terminal) = bsd_info(pid).map(|info| info.e_tdev) else {
            return false;
        };
        (0..3).any(|fd| {
            // SAFETY: a plain struct that the call fills, with its size.
            unsafe {
                let mut info: VnodeFd = std::mem::zeroed();
                let size = std::mem::size_of_val(&info) as libc::c_int;
                let read = libc::proc_pidfdinfo(
                    pid,
                    fd,
                    PROC_PIDFDVNODEINFO,
                    (&raw mut info).cast(),
                    size,
                );
                read == size && info.vnode.vi_stat.vst_rdev == terminal
            }
        })
    }
}

impl Jobs<'_> {
    /// Verifies that the kernel foreground process group of `self.master`
    /// currently matches `expected_job = (pgid, leader_born_us)`, belongs to
    /// `self.session`, has the matching non-stopped leader process, and is
    /// readable right now. Fails closed on any error or mismatch.
    pub(super) fn verify_foreground_job(&self, expected_job: (i32, u64)) -> bool {
        let (expected_pgid, expected_born) = expected_job;
        if expected_pgid <= 1 {
            return false;
        }
        let fg = self.group();
        if fg != expected_pgid {
            return false;
        }
        self.members(fg)
            .iter()
            .any(|m| m.pid == expected_pgid && m.born == expected_born && !m.stopped)
    }

    /// Queries the live kernel foreground process group `(pgid, leader_born_us)`
    /// for `self.master` within `self.session`, returning `None` if unavailable,
    /// stopped, or without a readable leader.
    pub(super) fn live_foreground_job(&self) -> Option<(i32, u64)> {
        let fg = self.group();
        if fg <= 1 {
            return None;
        }
        self.members(fg)
            .iter()
            .find(|m| m.pid == fg && !m.stopped)
            .map(|m| (fg, m.born))
    }
}

/// `None` for a process that has ended.
fn bsd_info(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
    // SAFETY: a plain struct that the call fills, with its size.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        (read == size).then_some(info)
    }
}

pub(super) fn signal_group(group: libc::pid_t, signal: libc::c_int) {
    // Group 0 and 1 would reach far more than what rusterm started.
    if group > 1 {
        // SAFETY: a plain system call.
        unsafe { libc::killpg(group, signal) };
    }
}

pub(super) fn group_exists(group: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::killpg(group, 0) == 0 }
}

/// Read what is ready, up to `limit` bytes. The flag is true at end of file.
pub(super) fn read_ready(mut master: &File, into: &mut Vec<u8>, limit: usize) -> bool {
    let mut chunk = [0u8; 8192];
    while into.len() < limit {
        match master.read(&mut chunk) {
            Ok(0) => return true,
            Ok(count) => into.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return false,
            // EIO: every holder of the slave side is gone.
            Err(_) => return true,
        }
    }
    false
}

/// The event queue of one I/O thread.
pub(super) struct Queue(OwnedFd);

impl Queue {
    const WAKE: usize = 0;

    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: kqueue returns a new fd that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(check(libc::kqueue())?) };
        let queue = Self(fd);
        queue.change(
            Self::WAKE,
            libc::EVFILT_USER,
            libc::EV_ADD | libc::EV_CLEAR,
            0,
        )?;
        Ok(queue)
    }

    fn change(&self, ident: usize, filter: i16, flags: u16, fflags: u32) -> io::Result<()> {
        let change = libc::kevent {
            ident,
            filter,
            flags,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one valid change and no output buffer.
        check(unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        })?;
        Ok(())
    }

    /// Make `wait` return. Any thread may call this.
    pub(super) fn wake(&self) {
        // A failure leaves nothing to do: the queue is gone with its thread.
        let _ = self.change(Self::WAKE, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER);
    }

    pub(super) fn watch_master(&self, master: &File) -> io::Result<()> {
        let fd = master.as_raw_fd() as usize;
        self.change(fd, libc::EVFILT_READ, libc::EV_ADD, 0)?;
        self.change(fd, libc::EVFILT_WRITE, libc::EV_ADD | libc::EV_DISABLE, 0)
    }

    /// Ask to be woken when the PTY takes more input.
    pub(super) fn watch_writable(&self, master: &File, on: bool) {
        let flags = if on {
            libc::EV_ENABLE
        } else {
            libc::EV_DISABLE
        };
        let _ = self.change(master.as_raw_fd() as usize, libc::EVFILT_WRITE, flags, 0);
    }

    pub(super) fn forget_master(&self, master: &File) {
        let fd = master.as_raw_fd() as usize;
        let _ = self.change(fd, libc::EVFILT_READ, libc::EV_DELETE, 0);
        let _ = self.change(fd, libc::EVFILT_WRITE, libc::EV_DELETE, 0);
    }

    /// Ask to be told when the process ends. False when it already has.
    pub(super) fn watch_exit(&self, process: libc::pid_t) -> bool {
        self.change(
            process as usize,
            libc::EVFILT_PROC,
            libc::EV_ADD | libc::EV_ONESHOT,
            libc::NOTE_EXIT,
        )
        .is_ok()
    }

    /// Sleep until an event or the timeout. True when the watched process
    /// ended. It is not reaped yet.
    pub(super) fn wait(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let timeout = timeout.map(|duration| libc::timespec {
            tv_sec: duration.as_secs() as libc::time_t,
            tv_nsec: libc::c_long::from(duration.subsec_nanos()),
        });
        // SAFETY: kevent is plain data, so zeros are a valid value.
        let mut events: [libc::kevent; 4] = unsafe { std::mem::zeroed() };
        // SAFETY: the buffer holds `events.len()` entries.
        let count = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                timeout
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
            )
        };
        match check(count) {
            Ok(count) => Ok(events[..count as usize]
                .iter()
                .any(|event| event.filter == libc::EVFILT_PROC)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(false),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn a_tab_names_its_terminal() {
        let command = command(&SpawnOptions::new("/bin/sh", "/"));

        for name in ["TERM_PROGRAM", "LC_TERMINAL"] {
            assert!(command
                .get_envs()
                .any(|(k, v)| k == name && v.is_some_and(|v| v == "rusterm")));
        }
    }

    #[test]
    fn a_tab_of_the_hive_preview_does_not_pass_its_data_folder_on() {
        let command = command(&SpawnOptions::new("/bin/sh", "/"));

        assert!(command
            .get_envs()
            .any(|(key, value)| key == "RUSTERM_HIVE_PREVIEW" && value.is_none()));
    }

    #[test]
    fn variables_to_remove_are_not_inherited() {
        let mut options = SpawnOptions::new("/bin/sh", "/");
        options.env_remove.push("HOME".into());

        let command = command(&options);

        assert!(command
            .get_envs()
            .any(|(key, value)| key == "HOME" && value.is_none()));
    }

    #[test]
    fn a_profile_tab_does_not_inherit_any_anthropic_variable() {
        const NAME: &str = "ANTHROPIC_CUSTOM_HEADERS";
        if std::env::var_os(NAME).is_none() {
            let out = Command::new(std::env::current_exe().unwrap())
                .env(NAME, "fixture")
                .args([
                    "--exact",
                    "terminal::pty::env_tests::a_profile_tab_does_not_inherit_any_anthropic_variable",
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
            return;
        }
        for (mode, dropped) in [("native", false), ("oauth", true), ("api_key", true)] {
            let options = SpawnOptions::new("/bin/sh", "/").env("RUSTERM_AUTH_SOURCE", mode);

            let command = command(&options);

            assert_eq!(
                command.get_envs().any(|(k, v)| k == NAME && v.is_none()),
                dropped,
                "{mode}"
            );
        }
    }

    #[test]
    fn a_tab_of_any_sign_in_does_not_inherit_the_claude_folder() {
        for mode in ["native", "oauth", "api_key"] {
            let options = SpawnOptions::new("/bin/sh", "/").env("RUSTERM_AUTH_SOURCE", mode);

            let command = command(&options);

            assert!(command
                .get_envs()
                .any(|(key, value)| key == "CLAUDE_CONFIG_DIR" && value.is_none()));
        }
    }
}
