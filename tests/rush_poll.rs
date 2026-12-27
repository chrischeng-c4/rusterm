//! What asking the daemon of Rush for its numbers costs (#431).
//!
//! It starts the real `rustermd` with its own `HOME`, and a real daemon of
//! Rush, from `RUSTERM_TEST_RUSH`, in a folder below it.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::daemon::SpawnSessionRequest;
use rusterm::daemon_client::DaemonClient;
use rusterm::terminal::SpawnOptions;

const PATIENCE: Duration = Duration::from_secs(20);

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Daemon {
    dir: PathBuf,
    socket: PathBuf,
    child: Child,
}

impl Daemon {
    fn start() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        // Short, because the path of a socket has a small limit.
        let dir = PathBuf::from(format!("/tmp/hg-poll-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("pty.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_rusterm"))
            .args(["daemon", "serve", "--socket"])
            .arg(&socket)
            .alone()
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(dir.join("rustermd.err")).unwrap())
            .spawn()
            .unwrap();
        let daemon = Self { dir, socket, child };
        let deadline = Instant::now() + PATIENCE;
        while DaemonClient::connect(&daemon.socket).is_err() {
            assert!(Instant::now() < deadline, "rustermd did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    /// Where `rustermd` looks for the daemon of Rush.
    fn rush_dir(&self) -> PathBuf {
        self.dir.join("Library/Application Support/rusterm/rush")
    }

    /// Opens one quiet tab whose program is named `rush`, which is `program`.
    fn open_rush(&self, program: &std::path::Path) {
        let rush = self.dir.join("rush");
        std::os::unix::fs::symlink(program, &rush).unwrap();
        let mut options = SpawnOptions::new(&rush, &self.dir)
            .env("PATH", "/usr/bin:/bin")
            .env("HISTFILE", "/dev/null");
        options.alone();
        options = options.env("HOME", self.dir.to_str().unwrap());
        let request = SpawnSessionRequest::from_options("poll".into(), options, false);
        DaemonClient::connect(&self.socket)
            .unwrap()
            .spawn_session(request)
            .unwrap();
    }

    /// What a window does to hear of changes. It is one as long as the
    /// connection is open.
    fn window(&self) -> BufReader<UnixStream> {
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream.write_all(b"{\"op\":\"subscribe\"}\n").unwrap();
        let mut window = BufReader::new(stream);
        let mut ok = String::new();
        window.read_line(&mut ok).unwrap();
        assert!(ok.contains("\"ok\""), "{ok}");
        window
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // SIGTERM, so that it ends the programs of its tabs.
        // SAFETY: the child of this test, which is not reaped yet.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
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

#[allow(deprecated)] // The clock of macOS in `libc`; the other crate is not used here.
fn ticks(ticks: u64) -> Duration {
    let mut base = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: `base` is valid for the call.
    unsafe { libc::mach_timebase_info(&mut base) };
    Duration::from_nanos(ticks * u64::from(base.numer) / u64::from(base.denom))
}

/// What one quiet `rush` tab costs in a minute, in `rustermd` and in the daemon
/// of Rush, without a window and with one.
///
/// RUSTERM_TEST_RUSH=<rush> cargo test --release --test rush_poll measure -- --ignored --nocapture
#[test]
#[ignore = "a measurement, needs a rush"]
fn measure_one_quiet_rush_tab() {
    let rush = PathBuf::from(std::env::var_os("RUSTERM_TEST_RUSH").expect("RUSTERM_TEST_RUSH"));
    let daemon = Daemon::start();
    daemon.open_rush(&rush);
    let pid_file = daemon.rush_dir().join("daemon.pid");
    let deadline = Instant::now() + PATIENCE;
    let rush_pid: libc::pid_t = loop {
        let found = fs::read_to_string(&pid_file).ok();
        if let Some(pid) = found.and_then(|p| p.trim().parse().ok()) {
            break pid;
        }
        assert!(Instant::now() < deadline, "no daemon of Rush");
        std::thread::sleep(Duration::from_millis(10));
    };
    let rustermd = daemon.child.id() as libc::pid_t;
    for window in [false, true] {
        let open = window.then(|| daemon.window());
        std::thread::sleep(Duration::from_secs(5));
        let (a, b, since) = (used(rustermd), used(rush_pid), Instant::now());
        std::thread::sleep(Duration::from_secs(60));
        let (c, d) = (used(rustermd), used(rush_pid));
        let seconds = since.elapsed().as_secs_f64();
        for (name, before, after) in [("rustermd", a, c), ("rush daemon", b, d)] {
            println!(
                "window {window}, {name}: {:.1} ms of the processor, {:.1} wakes in a second",
                (after.0 - before.0).as_secs_f64() * 1e3,
                (after.1 - before.1) as f64 / seconds
            );
        }
        drop(open);
    }
    // SAFETY: the daemon that this test's rustermd started, in its own folder.
    unsafe { libc::kill(rush_pid, libc::SIGTERM) };
}
