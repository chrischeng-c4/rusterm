//! Cross-process `flock` contention, cancellation, and mutual-exclusion tests.
//!
//! Spawns the current test binary as an isolated child process using
//! `tests/support/home.rs::Alone::alone()` (no shell scripts, no fixed sleeps,
//! no real user data, atomic temp dir creation). Uses a dedicated handshake file
//! inside the test's own exclusive temp directory instead of parsing libtest stdout.

#[path = "support/home.rs"]
mod home;

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::local_store::{CancelFlag, LockWait, StoreError, StoreLock};

const CHILD_MODE_ENV: &str = "RUSTERM_LOCK_CHILD_MODE";
const CHILD_DIR_ENV: &str = "RUSTERM_LOCK_CHILD_DIR";
const LOCK_FILE: &str = "cross-proc.lock";
const READY_FILE: &str = "holder.ready";
const TURN_ROUNDS: usize = 5;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = home::home();
        for _ in 0..1000 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("ls-proc-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

/// Ensures ONLY our own spawned child process is reaped/killed if a test panics early.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(mode: &str, dir: &Path) -> Self {
        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = Command::new(exe);
        cmd.alone()
            .env(CHILD_MODE_ENV, mode)
            .env(CHILD_DIR_ENV, dir)
            .args(["--exact", "child_flock_worker_entry", "--nocapture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd.spawn().expect("spawn child test process");
        Self(Some(child))
    }

    fn child_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already taken")
    }

    fn wait_with_diagnostics(mut self) -> std::process::ExitStatus {
        let child = self.0.take().expect("child already taken");
        let output = child.wait_with_output().expect("wait child output");
        if !output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            panic!(
                "child exited with {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
        }
        output.status
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // Close stdin first so a holding child exits cooperatively.
            drop(child.stdin.take());
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

fn wait_for_ready_file(guard: &mut ChildGuard, ready_path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mu = std::sync::Mutex::new(());
    let cv = std::sync::Condvar::new();
    loop {
        if ready_path.exists() {
            return;
        }
        if let Some(status) = guard.child_mut().try_wait().expect("try_wait child") {
            let mut stdout = String::new();
            let mut stderr = String::new();
            if let Some(mut out) = guard.child_mut().stdout.take() {
                let _ = out.read_to_string(&mut stdout);
            }
            if let Some(mut err) = guard.child_mut().stderr.take() {
                let _ = err.read_to_string(&mut stderr);
            }
            panic!(
                "child exited with {status} before creating ready file {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                ready_path.display()
            );
        }
        let now = Instant::now();
        if now >= deadline {
            panic!(
                "timed out waiting for child ready file {}",
                ready_path.display()
            );
        }
        let step = (deadline - now).min(Duration::from_millis(10));
        let g = mu.lock().expect("wait mutex");
        let _ = cv.wait_timeout(g, step);
    }
}

fn try_lock_nb(lock_path: &Path) -> bool {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .expect("open lock file");
    // SAFETY: `file.as_raw_fd()` is valid and owned by `file`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        true
    } else {
        false
    }
}

fn wait_for_log_line(path: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mu = std::sync::Mutex::new(());
    let cv = std::sync::Condvar::new();
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            if text.lines().any(|l| l == expected) {
                return;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            panic!("timed out waiting for '{expected}' in {}", path.display());
        }
        let step = (deadline - now).min(Duration::from_millis(5));
        let g = mu.lock().expect("wait mutex");
        let _ = cv.wait_timeout(g, step);
    }
}

/// Child entry invoked only when `RUSTERM_LOCK_CHILD_MODE` is set.
#[test]
fn child_flock_worker_entry() {
    let Ok(mode) = std::env::var(CHILD_MODE_ENV) else {
        return;
    };
    let dir = PathBuf::from(std::env::var(CHILD_DIR_ENV).expect("child dir env"));
    let lock_path = dir.join(LOCK_FILE);

    match mode.as_str() {
        "hold" => {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&lock_path)
                .expect("child open lock file");
            // SAFETY: `file.as_raw_fd()` is valid and owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(rc, 0, "child failed to acquire exclusive flock");

            let ready_path = dir.join(READY_FILE);
            let mut ready = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&ready_path)
                .expect("create handshake ready file");
            writeln!(ready, "LOCKED").expect("write ready marker");
            ready.sync_all().expect("sync ready marker");
            drop(ready);

            // Hold until parent writes release byte or closes stdin.
            let mut buf = [0u8; 1];
            let _ = std::io::stdin().read(&mut buf);
            unsafe {
                let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            drop(file);
        }
        "turns" => {
            let counter_path = dir.join("turns.log");
            let wait = LockWait::with_timeout(Duration::from_secs(5));
            for i in 0..TURN_ROUNDS {
                wait_for_log_line(
                    &counter_path,
                    &format!("parent-exit-{i}"),
                    Duration::from_secs(5),
                );
                let lock = StoreLock::acquire(&dir, LOCK_FILE, &wait).expect("child acquire");
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&counter_path)
                    .expect("open turns.log");
                writeln!(f, "child-enter-{i}").expect("write enter");
                f.flush().expect("flush enter");
                writeln!(f, "child-exit-{i}").expect("write exit");
                f.flush().expect("flush exit");
                drop(lock);
            }
        }
        other => panic!("unexpected child mode: {other}"),
    }
}

#[test]
fn cross_process_cancel_while_child_holds_flock_returns_cancelled() {
    let temp = TempDir::new("xproc-cancel");
    let lock_path = temp.path().join(LOCK_FILE);
    let ready_path = temp.path().join(READY_FILE);
    let mut guard = ChildGuard::spawn("hold", temp.path());

    wait_for_ready_file(&mut guard, &ready_path, Duration::from_secs(5));
    let ready_text = fs::read_to_string(&ready_path).expect("read ready marker");
    assert_eq!(
        ready_text.trim(),
        "LOCKED",
        "child must confirm flock is held"
    );
    assert!(
        !try_lock_nb(&lock_path),
        "OS flock must be genuinely held by child process"
    );

    let cancel = CancelFlag::new();
    let cancel_trigger = cancel.clone();
    let dir = temp.path().to_owned();
    let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
    let waiter = std::thread::spawn(move || {
        let _ = started_tx.try_send(());
        let wait = LockWait::with_timeout(Duration::from_secs(5)).with_cancel(cancel);
        StoreLock::acquire_until(&dir, LOCK_FILE, &wait, Instant::now() + wait.timeout)
    });

    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("waiter thread started");
    // NOTE: `started_rx` only confirms the call began (general cross-process cancel);
    // deterministic proof that the helper opened its FD and hit real OS flock contention
    // before cancellation is covered by `src/local_store/lock_tests.rs` via
    // `HelperContendedFlock`.
    // Child still holds the OS lock while we cancel.
    assert!(!try_lock_nb(&lock_path), "child must still hold flock");
    cancel_trigger.cancel();

    let res = waiter.join().expect("waiter join");
    assert!(
        matches!(res, Err(StoreError::Cancelled(_))),
        "cancelled cross-process waiter must return Cancelled, got {}",
        if res.is_ok() {
            "Ok(StoreLock)".into()
        } else {
            format!("{:?}", res.err())
        }
    );

    // Child STILL holds the lock after waiter returned Cancelled.
    assert!(
        !try_lock_nb(&lock_path),
        "child must still hold flock after waiter cancelled"
    );

    let mut stdin = guard.child_mut().stdin.take().expect("child stdin");
    let _ = writeln!(stdin, "RELEASE");
    let _ = stdin.flush();
    drop(stdin);
    let status = guard.wait_with_diagnostics();
    assert!(status.success(), "child must exit cleanly: {status}");

    // Normal acquisition succeeds once child releases.
    let ok = StoreLock::acquire(
        temp.path(),
        LOCK_FILE,
        &LockWait::with_timeout(Duration::from_secs(2)),
    );
    assert!(ok.is_ok(), "parent must acquire flock after child exits");
}

#[test]
fn cross_process_mutual_exclusion_and_turn_taking() {
    let temp = TempDir::new("xproc-turns");
    let counter_path = temp.path().join("turns.log");
    let guard = ChildGuard::spawn("turns", temp.path());

    let wait = LockWait::with_timeout(Duration::from_secs(5));
    for i in 0..TURN_ROUNDS {
        if i > 0 {
            wait_for_log_line(
                &counter_path,
                &format!("child-exit-{}", i - 1),
                Duration::from_secs(5),
            );
        }
        let lock = StoreLock::acquire(temp.path(), LOCK_FILE, &wait).expect("parent acquire");
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&counter_path)
            .expect("open turns.log");
        writeln!(f, "parent-enter-{i}").expect("write enter");
        f.flush().expect("flush enter");
        writeln!(f, "parent-exit-{i}").expect("write exit");
        f.flush().expect("flush exit");
        drop(lock);
    }

    let status = guard.wait_with_diagnostics();
    assert!(status.success(), "child must exit cleanly: {status}");

    let log = fs::read_to_string(&counter_path).expect("read turns.log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines.len(),
        TURN_ROUNDS * 4,
        "expected all enter/exit records from both processes"
    );

    let mut expected = Vec::with_capacity(TURN_ROUNDS * 4);
    for i in 0..TURN_ROUNDS {
        expected.push(format!("parent-enter-{i}"));
        expected.push(format!("parent-exit-{i}"));
        expected.push(format!("child-enter-{i}"));
        expected.push(format!("child-exit-{i}"));
    }
    assert_eq!(
        lines,
        expected.iter().map(String::as_str).collect::<Vec<_>>(),
        "expected strict multi-round alternating handoff between parent and child:\n{log}"
    );
}
