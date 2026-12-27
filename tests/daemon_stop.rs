//! `rustermd` ends the programs of all tabs before it ends itself (issue #164).
//!
//! Each test starts the real program as a child process with its own `HOME`
//! and socket, so no other `rustermd` of this Mac is touched.

#[path = "support/home.rs"]
mod home;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant, SystemTime};

use home::Alone;
use rusterm::daemon::SpawnSessionRequest;
use rusterm::daemon_client::DaemonClient;
use rusterm::terminal::SpawnOptions;
use rusterm::SessionId;

const PATIENCE: Duration = Duration::from_secs(20);
/// How long a process that got SIGKILL may take to disappear. It is far less
/// than the life of a program that was never killed.
const REAPED: Duration = Duration::from_secs(2);

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A program that ignores the hangup and writes its process id to `$1`.
const STUBBORN: &str = "trap '' HUP; echo $$ > \"$1.new\"; mv \"$1.new\" \"$1\"; \
                        while :; do /bin/sleep 0.2; done";

/// A program that needs two seconds after the hangup to save its file, as
/// Claude does. It writes its process id to `$1` and the file to `$1.saved`.
const SAVES: &str =
    "trap 'trap \"\" HUP; /bin/sleep 2; echo complete > \"$1.saved\"; exit 0' HUP; \
                     echo $$ > \"$1.new\"; mv \"$1.new\" \"$1\"; \
                     while :; do /bin/sleep 0.2; done";

/// How long a stop of all tabs waits for programs before it kills them.
const STOP_GRACE: Duration = Duration::from_secs(10);

struct Daemon {
    dir: PathBuf,
    socket: PathBuf,
    child: Child,
    pid_files: Vec<PathBuf>,
}

impl Daemon {
    fn start() -> Self {
        let daemon = Self::spawn();
        let deadline = Instant::now() + PATIENCE;
        while DaemonClient::connect(&daemon.socket).is_err() {
            assert!(Instant::now() < deadline, "rustermd did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    /// Starts it and does not wait.
    fn spawn() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        // Short, because the path of a socket has a small limit.
        let dir = PathBuf::from(format!("/tmp/hg-stop-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("pty.sock");
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusterm"));
        command.alone();
        // It inherits nothing: what started this test may have left descriptors
        // open, and the programs of the tabs would get them too.
        // SAFETY: `fcntl` may be called between `fork` and `exec`.
        unsafe {
            command.pre_exec(|| {
                for fd in 3..1024 {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
        let child = command
            .args(["daemon", "serve", "--socket"])
            .arg(&socket)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(dir.join("rustermd.err")).unwrap())
            .spawn()
            .unwrap();
        Self {
            dir,
            socket,
            child,
            pid_files: Vec::new(),
        }
    }

    /// The file that the program of tab `n` saves.
    fn saved(&self, n: usize) -> String {
        fs::read_to_string(self.dir.join(format!("pid-{n}.saved"))).unwrap_or_default()
    }

    fn client(&self) -> DaemonClient {
        DaemonClient::connect(&self.socket).unwrap()
    }

    /// Opens a tab that runs `script`. `$1` in it is the file for the process
    /// id of the program that must be gone later.
    fn open(&mut self, script: &str) -> (SessionId, libc::pid_t) {
        let file = self.dir.join(format!("pid-{}", self.pid_files.len()));
        self.pid_files.push(file.clone());
        let mut options = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", script, "sh", file.to_str().unwrap()])
            .env("PATH", "/usr/bin:/bin");
        options.alone();
        let request = SpawnSessionRequest::from_options("stop".into(), options, false);
        let id = self.client().spawn_session(request).unwrap().id;
        let deadline = Instant::now() + PATIENCE;
        let pid = loop {
            if let Some(pid) = read_pid(&file) {
                break pid;
            }
            assert!(Instant::now() < deadline, "the program did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        (id, pid)
    }

    /// Opens a tab with an interactive shell that waits for a key. Its home
    /// folder is its own.
    fn open_quiet(&mut self, n: usize, shell: PathBuf) {
        let home = self.dir.join(format!("home-{n}"));
        fs::create_dir_all(&home).unwrap();
        let mut options = SpawnOptions::new(shell, "/").args(["-i"]);
        options.alone();
        let options = options
            .env("HOME", home)
            .env("HISTFILE", "/dev/null")
            .env("PATH", "/usr/bin:/bin");
        let request = SpawnSessionRequest::from_options("stop".into(), options, false);
        self.client().spawn_session(request).unwrap();
    }

    /// Waits until `rustermd` has ended and its socket is gone. Returns what
    /// [`Self::wait_for_the_process`] does.
    fn wait_for_end(&mut self) -> Duration {
        let longest = self.wait_for_the_process();
        assert!(!self.socket.exists(), "the socket is left");
        longest
    }

    /// Returns the longest time between two looks: when it is long, this test
    /// stood still and does not know when `rustermd` ended.
    fn wait_for_the_process(&mut self) -> Duration {
        let deadline = Instant::now() + PATIENCE;
        let (mut looked, mut longest) = (Instant::now(), Duration::ZERO);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "rustermd did not end");
            std::thread::sleep(Duration::from_millis(5));
            longest = longest.max(looked.elapsed());
            looked = Instant::now();
        }
        assert!(self.child.wait().unwrap().success());
        longest
    }

    /// When the client wrote down the stop: after the status and the look at
    /// the programs, and before it asked for the stop. `None` when the status
    /// did not come.
    fn recorded(&self) -> Option<SystemTime> {
        let record = fs::metadata(self.dir.join("pty.sock.stopping"));
        record.and_then(|found| found.modified()).ok()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for pid in self.pid_files.iter().filter_map(|file| read_pid(file)) {
            // SAFETY: plain system calls on a group that this test started.
            unsafe {
                if libc::getpgid(pid) == pid {
                    libc::killpg(pid, libc::SIGKILL);
                }
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn read_pid(file: &std::path::Path) -> Option<libc::pid_t> {
    fs::read_to_string(file).ok()?.trim().parse().ok()
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn assert_gone(pids: &[libc::pid_t]) {
    let deadline = Instant::now() + REAPED;
    while pids.iter().any(|&pid| alive(pid)) {
        assert!(
            Instant::now() < deadline,
            "programs still run after rustermd ended: {:?}",
            pids.iter().filter(|&&pid| alive(pid)).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_program_that_ignores_the_hangup_is_gone_with_rustermd() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(STUBBORN);
    daemon.client().shutdown().unwrap();
    daemon.wait_for_end();
    assert_gone(&[pid]);
}

#[test]
fn a_foreground_job_that_ignores_the_hangup_is_gone_with_rustermd() {
    let mut daemon = Daemon::start();
    // The shell gives the terminal to a job of its own group.
    let script = format!(
        "set -m; /bin/sh -c '{}' sh \"$1\"; :",
        STUBBORN.replace('\'', "'\\''")
    );
    let (_, job) = daemon.open(&script);
    // SAFETY: a plain system call.
    let group = unsafe { libc::getpgid(job) };
    assert_eq!(group, job, "the job has no group of its own");
    daemon.client().shutdown().unwrap();
    daemon.wait_for_end();
    assert_gone(&[job]);
}

#[test]
fn ten_stubborn_tabs_share_one_waiting_time() {
    let mut daemon = Daemon::start();
    let pids: Vec<_> = (0..10).map(|_| daemon.open(STUBBORN).1).collect();
    let started = Instant::now();
    daemon.client().shutdown().unwrap();
    daemon.wait_for_end();
    let took = started.elapsed();
    assert_gone(&pids);
    // One waiting time: ten of them would be far longer.
    assert!(
        took >= STOP_GRACE - Duration::from_millis(500) && took < STOP_GRACE * 3 / 2,
        "the stop took {took:?}"
    );
}

#[test]
fn sigterm_waits_for_the_programs() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(STUBBORN);
    // SAFETY: the child of this test.
    unsafe { libc::kill(daemon.child.id() as libc::pid_t, libc::SIGTERM) };
    daemon.wait_for_end();
    assert_gone(&[pid]);
}

/// The path belongs to somebody else by then, for example to a newer `rustermd`.
/// There is no tab, so the stop is quick and nothing else ends the wait.
#[test]
fn sigterm_ends_rustermd_without_its_socket_file() {
    let mut daemon = Daemon::start();
    fs::remove_file(&daemon.socket).unwrap();
    let other = UnixListener::bind(&daemon.socket).unwrap();
    other.set_nonblocking(true).unwrap();
    // SAFETY: the child of this test.
    unsafe { libc::kill(daemon.child.id() as libc::pid_t, libc::SIGTERM) };
    daemon.wait_for_the_process();
    assert!(other.accept().is_err(), "the other one was called");
    let reached = UnixStream::connect(&daemon.socket).and_then(|_| other.accept());
    assert!(reached.is_ok(), "its socket file is gone");
}

#[test]
fn two_requests_at_once_both_wait_for_the_programs() {
    let mut daemon = Daemon::start();
    let pids: Vec<_> = (0..3).map(|_| daemon.open(STUBBORN).1).collect();
    let clients = [daemon.client(), daemon.client()];
    let barrier = Barrier::new(clients.len());
    std::thread::scope(|scope| {
        for client in &clients {
            scope.spawn(|| {
                barrier.wait();
                client.shutdown().unwrap();
            });
        }
    });
    daemon.wait_for_end();
    assert_gone(&pids);
}

#[test]
fn a_tab_that_was_just_closed_is_gone_with_rustermd() {
    let mut daemon = Daemon::start();
    let (id, pid) = daemon.open(STUBBORN);
    let client = daemon.client();
    client.close_session(id).unwrap();
    client.shutdown().unwrap();
    daemon.wait_for_end();
    assert_gone(&[pid]);
}

/// The script of a shell that runs `program` as a job with a group of its own.
fn as_job(program: &str) -> String {
    format!(
        "set -m; /bin/sh -c '{}' sh \"$1\"; :",
        program.replace('\'', "'\\''")
    )
}

/// The script of a shell that runs `program` in its own group.
fn as_child(program: &str) -> String {
    format!(
        "/bin/sh -c '{}' sh \"$1\"; :",
        program.replace('\'', "'\\''")
    )
}

#[test]
fn a_foreground_job_has_the_time_to_save_its_file() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_job(SAVES));
    daemon.client().shutdown().unwrap();
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

#[test]
fn a_program_beside_its_shell_has_the_time_to_save_its_file() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_child(SAVES));
    // SAFETY: the child of this test.
    unsafe { libc::kill(daemon.child.id() as libc::pid_t, libc::SIGTERM) };
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

#[test]
fn programs_that_end_at_the_hangup_do_not_make_the_stop_wait() {
    let mut daemon = Daemon::start();
    let ends = "echo $$ > \"$1.new\"; mv \"$1.new\" \"$1\"; exec /bin/sleep 60";
    let pids = [
        daemon.open(ends).1,
        daemon.open(&as_job(ends)).1,
        daemon.open(&as_child(ends)).1,
    ];
    let (started, clock) = (Instant::now(), SystemTime::now());
    let client = daemon.client();
    let greeted = started.elapsed();
    client.shutdown().unwrap();
    let answered = started.elapsed();
    let pause = daemon.wait_for_end();
    let took = started.elapsed();
    // Which part was late, because it is seldom late (#324).
    let recorded = daemon.recorded().map(|at| at.duration_since(clock));
    let said = fs::read_to_string(daemon.dir.join("rustermd.err")).unwrap();
    assert!(
        took < Duration::from_secs(3),
        "the stop took {took:?}: greeted after {greeted:?}, recorded after {recorded:?}, \
         answered after {answered:?}, then {:?} to the end with {pause:?} between two looks; \
         rustermd said {said:?}",
        took - answered
    );
    assert_gone(&pids);
}

#[test]
fn closing_one_tab_kills_a_stubborn_program_soon() {
    let mut daemon = Daemon::start();
    let (id, pid) = daemon.open(STUBBORN);
    daemon.client().close_session(id).unwrap();
    let started = Instant::now();
    assert_gone(&[pid]);
    assert!(started.elapsed() < REAPED);
}

#[test]
fn daemon_stop_of_the_command_line_returns_after_the_programs() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(STUBBORN);
    let stopped = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .args(["daemon", "stop", "--socket"])
        .arg(&daemon.socket)
        .alone()
        .env("HOME", &daemon.dir)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(!daemon.socket.exists(), "it returned before rustermd ended");
    daemon.wait_for_end();
    assert_gone(&[pid]);
}

#[test]
fn a_second_sigterm_does_not_cut_the_stop_short() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_job(SAVES));
    let rustermd = daemon.child.id() as libc::pid_t;
    // SAFETY: the child of this test.
    unsafe { libc::kill(rustermd, libc::SIGTERM) };
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: as above; it is not reaped yet, so the id is still its own.
    unsafe { libc::kill(rustermd, libc::SIGTERM) };
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

#[test]
fn a_second_rustermd_cannot_start_while_the_first_stops() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_job(SAVES));
    daemon.client().shutdown().unwrap();
    let mut second = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .args(["daemon", "serve", "--socket"])
        .arg(&daemon.socket)
        .alone()
        .env("HOME", &daemon.dir)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + PATIENCE;
    while second.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = second.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let second = second.wait_with_output().unwrap();
    assert!(!second.status.success(), "a second rustermd ran");
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(said.contains("already running"), "{said}");
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

/// What an idle `rustermd` costs in a minute: without a tab, with five quiet
/// shells, and with a tab of a program named `rush`, for which `rustermd` asks
/// the daemon of Rush. A thread whose processor time does not grow did not wake.
///
/// cargo test --release --test daemon_stop measure_the_wakes -- --ignored --nocapture
#[test]
#[ignore = "a measurement"]
fn measure_the_wakes_of_an_idle_rustermd() {
    for (tabs, rush) in [(0, false), (5, false), (0, true)] {
        let mut daemon = Daemon::start();
        for n in 0..tabs {
            daemon.open_quiet(n, "/bin/sh".into());
        }
        if rush {
            let stand_in = daemon.dir.join("rush");
            std::os::unix::fs::symlink("/bin/sh", &stand_in).unwrap();
            daemon.open_quiet(tabs, stand_in);
        }
        let pid = daemon.child.id() as libc::pid_t;
        std::thread::sleep(Duration::from_secs(3));
        let (before, were, since) = (used(pid), threads(pid), Instant::now());
        std::thread::sleep(Duration::from_secs(60));
        let (after, seconds) = (used(pid), since.elapsed().as_secs_f64());
        println!(
            "{tabs} quiet shells, rush tab {rush}: {:.1} ms of the processor, \
             {:.1} wakes in a second",
            (after.0 - before.0).as_secs_f64() * 1e3,
            (after.1 - before.1) as f64 / seconds
        );
        for (thread, (name, time)) in threads(pid) {
            let was = were.get(&thread).map_or(Duration::ZERO, |was| was.1);
            println!("  {name:?}: {:.3} ms", (time - was).as_secs_f64() * 1e3);
        }
    }
}

/// Both threads that wait for a stop sleep until there is something to do
/// (#372). Before, each looked every 50 ms.
#[test]
fn an_idle_rustermd_does_not_wake() {
    let daemon = Daemon::start();
    let pid = daemon.child.id() as libc::pid_t;
    // The connection of the start is over.
    std::thread::sleep(Duration::from_secs(1));
    let before = used(pid).1;
    std::thread::sleep(Duration::from_secs(3));
    let wakes = used(pid).1 - before;
    assert!(wakes < 15, "it woke {wakes} times in 3 s");
}

fn send(daemon: &Daemon, signal: libc::c_int) {
    // SAFETY: the child of this test, which is not reaped yet, so the id is
    // still its own.
    unsafe { libc::kill(daemon.child.id() as libc::pid_t, signal) };
}

#[test]
fn sigint_waits_for_the_programs() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_job(SAVES));
    send(&daemon, libc::SIGINT);
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

#[test]
fn sigterm_and_sigint_at_once_end_rustermd_once() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_job(SAVES));
    send(&daemon, libc::SIGTERM);
    send(&daemon, libc::SIGINT);
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

#[test]
fn a_signal_does_not_cut_a_requested_stop_short() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_job(SAVES));
    daemon.client().shutdown().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    send(&daemon, libc::SIGTERM);
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

/// Far more signals than the handler has room to pass on. None of them may
/// hold up the thread that it interrupts.
#[test]
fn a_storm_of_signals_does_not_hang_the_stop() {
    let mut daemon = Daemon::start();
    let (_, pid) = daemon.open(&as_job(SAVES));
    let since = Instant::now();
    for n in 0..20_000 {
        if since.elapsed() > Duration::from_secs(1) {
            break;
        }
        send(&daemon, [libc::SIGTERM, libc::SIGINT][n % 2]);
        std::thread::sleep(Duration::from_micros(20));
    }
    daemon.wait_for_end();
    assert_eq!(daemon.saved(0), "complete\n");
    assert_gone(&[pid]);
}

/// The socket is there before `rustermd` has all of its threads.
#[test]
fn sigterm_during_the_start_ends_rustermd() {
    for _ in 0..10 {
        let mut daemon = Daemon::spawn();
        let deadline = Instant::now() + PATIENCE;
        while !daemon.socket.exists() {
            assert!(Instant::now() < deadline, "rustermd did not start");
            std::thread::yield_now();
        }
        send(&daemon, libc::SIGTERM);
        daemon.wait_for_end();
    }
}

/// What the signal handler writes to stays in `rustermd`, and the program of a
/// tab gets the signals as before.
#[test]
fn a_program_in_a_tab_gets_no_descriptor_and_no_blocked_signal() {
    let mut daemon = Daemon::start();
    let program = "echo $$ > \"$1.new\"; mv \"$1.new\" \"$1\"; exec /bin/sleep 60";
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let (_, pid) = daemon.open(program);
        // Until the shell has become `sleep`, it may hold descriptors of its
        // own.
        let deadline = Instant::now() + PATIENCE;
        while name_of(pid) != "sleep" {
            assert!(Instant::now() < deadline, "the program did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        let others: Vec<_> = descriptors(pid)
            .into_iter()
            .filter(|&(_, kind)| kind != libc::PROX_FDTYPE_VNODE as u32)
            .collect();
        assert!(others.is_empty(), "descriptors and kinds: {others:?}");
        // SAFETY: a program of a tab of this test.
        unsafe { libc::kill(pid, signal) };
        assert_gone(&[pid]);
    }
}

fn name_of(pid: libc::pid_t) -> String {
    let mut name = [0u8; 64];
    // SAFETY: `name` has room for the number of bytes that is named.
    let length = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
    String::from_utf8_lossy(&name[..length.max(0) as usize]).into_owned()
}

/// The open descriptors of a process: the number and the kind of each.
fn descriptors(pid: libc::pid_t) -> Vec<(i32, u32)> {
    // SAFETY: a structure of numbers, for which zeros are valid.
    let mut found: [libc::proc_fdinfo; 64] = unsafe { std::mem::zeroed() };
    let room = std::mem::size_of_val(&found) as libc::c_int;
    // SAFETY: `found` has room for the number of bytes that is named.
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            found.as_mut_ptr().cast(),
            room,
        )
    };
    assert!(filled > 0, "{}", std::io::Error::last_os_error());
    let count = filled as usize / std::mem::size_of::<libc::proc_fdinfo>();
    let found = found[..count].iter();
    found.map(|fd| (fd.proc_fd, fd.proc_fdtype)).collect()
}

/// What an idle `rustermd` costs in a minute, and how long a new connection
/// takes until its first answer, and until the status after it.
///
/// cargo test --release --test daemon_stop measure_an_idle -- --ignored --nocapture
#[test]
#[ignore = "a measurement"]
fn measure_an_idle_rustermd() {
    const ROUNDS: usize = 300;
    let daemon = Daemon::start();
    let pid = daemon.child.id() as libc::pid_t;
    std::thread::sleep(Duration::from_secs(1));
    let (before, since) = (used(pid), Instant::now());
    std::thread::sleep(Duration::from_secs(60));
    let (after, seconds) = (used(pid), since.elapsed().as_secs_f64());
    println!(
        "idle for {seconds:.1} s: {:.1} ms of the processor, {:.1} wakes in a second",
        (after.0 - before.0).as_secs_f64() * 1e3,
        (after.1 - before.1) as f64 / seconds
    );

    let mut times = [Vec::new(), Vec::new()];
    for round in 0..ROUNDS {
        // Not in step with anything that `rustermd` does at fixed times.
        std::thread::sleep(Duration::from_micros(
            3_000 + (round as u64 * 7_919) % 17_000,
        ));
        let start = Instant::now();
        let client = DaemonClient::connect(&daemon.socket).unwrap();
        times[0].push(start.elapsed());
        client.status().unwrap();
        times[1].push(start.elapsed());
    }
    for (name, times) in ["first answer", "with a status"].iter().zip(&mut times) {
        times.sort_unstable();
        let at = |part: usize| times[ROUNDS * part / 100].as_secs_f64() * 1e3;
        println!(
            "{name}: median {:.2} ms, 90 % {:.2}, 99 % {:.2}",
            at(50),
            at(90),
            at(99)
        );
    }
}

/// The threads of a process: each with its name and its processor time.
fn threads(pid: libc::pid_t) -> BTreeMap<u64, (String, Duration)> {
    const LIST_THREADS: libc::c_int = 6;
    let mut handles = [0u64; 256];
    let room = std::mem::size_of_val(&handles) as libc::c_int;
    // SAFETY: `handles` has room for the number of bytes that is named.
    let filled =
        unsafe { libc::proc_pidinfo(pid, LIST_THREADS, 0, handles.as_mut_ptr().cast(), room) };
    assert!(filled > 0, "{}", std::io::Error::last_os_error());
    let count = filled as usize / std::mem::size_of::<u64>();
    let size = std::mem::size_of::<libc::proc_threadinfo>() as libc::c_int;
    let mut found = BTreeMap::new();
    for &handle in &handles[..count] {
        // SAFETY: a structure of numbers, for which zeros are valid.
        let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
        let place: *mut libc::proc_threadinfo = &mut info;
        // SAFETY: `place` has room for `size` bytes.
        let filled = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTHREADINFO, handle, place.cast(), size)
        };
        // It has ended meanwhile.
        if filled != size {
            continue;
        }
        let name = info.pth_name.iter().take_while(|&&byte| byte != 0);
        let name = name.map(|&byte| byte as u8 as char).collect();
        // Already in nanoseconds, unlike the times of the whole process.
        let time = Duration::from_nanos(info.pth_user_time + info.pth_system_time);
        found.insert(handle, (name, time));
    }
    found
}

#[allow(deprecated)] // The clock of macOS in `libc`; the other crate is not used here.
fn ticks(ticks: u64) -> Duration {
    let mut base = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: `base` is valid for the call.
    unsafe { libc::mach_timebase_info(&mut base) };
    Duration::from_nanos(ticks * u64::from(base.numer) / u64::from(base.denom))
}

/// The processor time of this process so far, and how often it was woken.
fn used(pid: libc::pid_t) -> (Duration, u64) {
    // SAFETY: a structure of numbers, for which zeros are valid.
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let place: *mut libc::rusage_info_v2 = &mut info;
    // SAFETY: `place` has room for the version that is asked for.
    let result = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, place.cast()) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    let time = ticks(info.ri_user_time + info.ri_system_time);
    (time, info.ri_interrupt_wkups + info.ri_pkg_idle_wkups)
}
