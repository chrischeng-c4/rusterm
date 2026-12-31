//! End-to-end lifecycle tests for `rusterm daemon serve` loop scheduler
//! startup, isolation, failure handling, and bounded shutdown (`#398` / `#507`).
//!
//! Uses only the real compiled CLI binary with `alone()` from
//! `tests/support/home.rs`, private `0700` short `/tmp` directories, and
//! bounded waits/cleanup. Every `--socket <path>` is a custom socket mapped
//! to `<socket>.loops.json` and `<socket>.loops.json.lock`. Never touches real
//! user data or endpoints.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::daemon::DAEMON_PROTOCOL_VERSION;
use rusterm::daemon_client::DaemonClient;

const START_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
static SEQ: AtomicU64 = AtomicU64::new(0);

struct TestDaemon {
    dir: PathBuf,
    socket: PathBuf,
    child: Option<Child>,
}

impl TestDaemon {
    fn alloc_dir(label: &str) -> PathBuf {
        (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = PathBuf::from(format!("/tmp/rld-{}-{label}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => Some(dir),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 test dir failed: {e}"),
                }
            })
            .expect("allocate unique 0700 /tmp dir within 64 attempts")
    }

    fn custom_store_paths(socket: &Path) -> (PathBuf, PathBuf) {
        let name = socket
            .file_name()
            .expect("socket file name")
            .to_string_lossy();
        let parent = socket.parent().expect("socket parent");
        let store = parent.join(format!("{name}.loops.json"));
        let lock = parent.join(format!("{name}.loops.json.lock"));
        (store, lock)
    }

    fn spawn_in(dir: PathBuf, socket_name: &str, extra_env: &[(&str, &str)]) -> Self {
        let socket = dir.join(socket_name);
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusterm"));
        command.alone();
        // SAFETY: `fcntl` is async-signal-safe between `fork` and `exec`.
        unsafe {
            command.pre_exec(|| {
                for fd in 3..1024 {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
        command
            .args(["daemon", "serve", "--socket"])
            .arg(&socket)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(dir.join("rustermd.err")).expect("create stderr log"));
        for (k, v) in extra_env {
            command.env(k, v);
        }
        let child = command.spawn().expect("spawn rusterm daemon serve");
        let daemon = Self {
            dir,
            socket,
            child: Some(child),
        };
        let deadline = Instant::now() + START_TIMEOUT;
        while DaemonClient::connect_any_version(&daemon.socket).is_err() {
            assert!(
                Instant::now() < deadline,
                "rusterm daemon serve did not start within {START_TIMEOUT:?}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
        daemon
    }

    fn client(&self) -> DaemonClient {
        DaemonClient::connect_any_version(&self.socket).expect("connect daemon client")
    }

    fn poll_hello_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(hello) = self.client().hello(DAEMON_PROTOCOL_VERSION) {
                if hello.supports_loop_gate {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_stays_not_ready(&self, window: Duration, label: &str) {
        let deadline = Instant::now() + window;
        loop {
            let hello = self
                .client()
                .hello(DAEMON_PROTOCOL_VERSION)
                .expect("hello response while checking disabled gate");
            assert!(
                !hello.supports_loop_gate,
                "{label}: supports_loop_gate must stay false throughout bounded window"
            );
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        self.client()
            .status()
            .expect("status must remain available while gate is disabled");
    }

    fn try_parent_exclusive_lock(lock_path: &Path) -> Result<fs::File, std::io::Error> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)?;
        // SAFETY: `file` is an open valid file descriptor owned by this test.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Ok(file)
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn stop_via_cli(&mut self) -> bool {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
        cmd.alone();
        let mut stop_child = cmd
            .args(["daemon", "stop", "--socket"])
            .arg(&self.socket)
            .env("HOME", &self.dir)
            .env("TMPDIR", &self.dir)
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rusterm daemon stop");
        let stop_deadline = Instant::now() + STOP_TIMEOUT;
        let cli_ok = loop {
            match stop_child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if Instant::now() < stop_deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                _ => {
                    let pid = stop_child.id() as libc::pid_t;
                    // SAFETY: kills/reaps only the stop CLI child spawned by this test.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    let _ = stop_child.wait();
                    break false;
                }
            }
        };
        let exited = self.wait_exit_bounded(STOP_TIMEOUT);
        let socket_gone = !self.socket.exists();
        cli_ok && exited && socket_gone
    }

    fn stop_via_sigterm(&mut self) -> bool {
        if let Some(child) = self.child.as_ref() {
            let pid = child.id() as libc::pid_t;
            // SAFETY: signals only the child process started by this test.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        let exited = self.wait_exit_bounded(STOP_TIMEOUT);
        exited && !self.socket.exists()
    }

    fn wait_exit_bounded(&mut self, timeout: Duration) -> bool {
        let Some(ref mut child) = self.child else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child = None;
                    return status.success();
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                _ => return false,
            }
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = child.id() as libc::pid_t;
            // SAFETY: kills/reaps only the child process started by this test.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn write_0600(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("create 0600 file");
    std::io::Write::write_all(&mut f, bytes).expect("write 0600 file");
}

#[test]
fn daemon_serve_reports_loop_gate_on_custom_isolated_socket_and_stops_cleanly() {
    let dir = TestDaemon::alloc_dir("ready");
    let socket = dir.join("pty.sock");
    let (_, lock_path) = TestDaemon::custom_store_paths(&socket);
    let mut daemon = TestDaemon::spawn_in(dir, "pty.sock", &[]);
    let ready = daemon.poll_hello_ready(READY_TIMEOUT);
    let lock_while_running = if ready {
        Some(TestDaemon::try_parent_exclusive_lock(&lock_path))
    } else {
        None
    };
    let stopped = daemon.stop_via_cli();
    let lock_after_stop = if ready {
        Some(TestDaemon::try_parent_exclusive_lock(&lock_path))
    } else {
        None
    };
    assert!(
        stopped,
        "rusterm daemon stop must succeed, reap child, and remove socket within timeout"
    );
    assert!(
        ready,
        "rusterm daemon serve with isolated custom socket must attach <socket>.loops.json and advertise supports_loop_gate=true"
    );
    let err_while_running = lock_while_running
        .expect("checked lock while running")
        .expect_err("parent must NOT acquire exclusive flock while daemon holds custom store lock");
    assert_eq!(
        err_while_running.raw_os_error(),
        Some(libc::EWOULDBLOCK),
        "expected EWOULDBLOCK while daemon holds lock (got {err_while_running:?})"
    );
    let _released_lock = lock_after_stop
        .expect("checked lock after stop")
        .expect("parent must acquire exclusive nonblocking flock after clean daemon stop");
}

#[test]
fn daemon_serve_custom_socket_never_touches_release_or_preview_store() {
    let dir = TestDaemon::alloc_dir("custom");
    let release_store = dir.join("Library/Application Support/rusterm/loops.json");
    let preview_store = dir.join("Library/Application Support/rusterm-preview/loops.json");
    let rel_sentinel = b"{\"sentinel\":\"release-untouched\"}";
    let pre_sentinel = b"{\"sentinel\":\"preview-untouched\"}";
    write_0600(&release_store, rel_sentinel);
    write_0600(&preview_store, pre_sentinel);

    let mut daemon = TestDaemon::spawn_in(dir, "custom.sock", &[]);
    let ready = daemon.poll_hello_ready(READY_TIMEOUT);
    daemon.client().status().expect("status must work");
    let stopped = daemon.stop_via_cli();
    assert!(
        stopped,
        "custom socket daemon must stop cleanly and remove socket"
    );
    assert!(
        ready,
        "custom socket daemon must activate its isolated store before asserting release/preview untouched"
    );
    assert_eq!(
        fs::read(&release_store).expect("read release sentinel"),
        rel_sentinel,
        "custom socket daemon must never modify release loops.json"
    );
    assert_eq!(
        fs::read(&preview_store).expect("read preview sentinel"),
        pre_sentinel,
        "custom socket daemon must never modify preview loops.json"
    );
}

#[test]
fn daemon_serve_corrupt_custom_store_backs_up_original_recovers_and_sets_gate_true() {
    let dir = TestDaemon::alloc_dir("corrupt");
    let socket = dir.join("pty.sock");
    let (store_path, lock_path) = TestDaemon::custom_store_paths(&socket);
    let corrupt_bytes = b"{not-valid-json";
    write_0600(&store_path, corrupt_bytes);

    let mut daemon = TestDaemon::spawn_in(dir.clone(), "pty.sock", &[]);
    let ready = daemon.poll_hello_ready(READY_TIMEOUT);
    // Read the recovered store file directly (never call FileLoopStore::load()).
    let recovered_bytes = if ready {
        Some(fs::read(&store_path).expect("read recovered <socket>.loops.json directly"))
    } else {
        None
    };
    daemon
        .client()
        .status()
        .expect("daemon must keep terminal/status service running with corrupt store");
    let stopped = daemon.stop_via_cli();

    let backup_preserved = fs::read_dir(&dir)
        .expect("read test dir")
        .filter_map(Result::ok)
        .any(|entry| {
            let p = entry.path();
            p != store_path && p != lock_path && fs::read(p).is_ok_and(|b| b == corrupt_bytes)
        });
    assert!(stopped, "daemon must stop cleanly and remove socket");
    assert!(
        ready,
        "corrupt <socket>.loops.json must recover into valid state and advertise supports_loop_gate=true"
    );
    let raw = recovered_bytes.expect("recovered bytes captured while ready");
    let snapshot: rusterm::loops::LoopSnapshot = serde_json::from_slice(&raw)
        .expect("recovered <socket>.loops.json must deserialize directly as valid LoopSnapshot");
    assert!(
        snapshot.records.is_empty(),
        "recovered snapshot after corrupt file must start empty"
    );
    assert!(
        backup_preserved,
        "corrupt <socket>.loops.json bytes must be preserved in a separate backup file"
    );
}

#[test]
fn daemon_serve_unknown_hive_preview_channel_keeps_loop_gate_disabled() {
    let dir = TestDaemon::alloc_dir("hive-prev");
    let mut daemon = TestDaemon::spawn_in(dir, "pty.sock", &[("RUSTERM_HIVE_PREVIEW", "1")]);
    daemon.assert_stays_not_ready(
        Duration::from_millis(250),
        "unknown/special RUSTERM_HIVE_PREVIEW channel",
    );
    assert!(
        daemon.stop_via_sigterm(),
        "SIGTERM must stop daemon, reap child, and remove socket within timeout"
    );
}

#[test]
fn daemon_serve_symlink_custom_store_keeps_loop_gate_disabled_and_serves_status() {
    let dir = TestDaemon::alloc_dir("symlink");
    let target = dir.join("external-target.json");
    let sentinel = b"{\"sentinel\":\"symlink-target\"}";
    write_0600(&target, sentinel);
    let socket = dir.join("pty.sock");
    let (store_path, _) = TestDaemon::custom_store_paths(&socket);
    std::os::unix::fs::symlink(&target, &store_path).expect("create symlink <socket>.loops.json");

    let mut daemon = TestDaemon::spawn_in(dir, "pty.sock", &[]);
    daemon.assert_stays_not_ready(Duration::from_millis(250), "symlink <socket>.loops.json");
    assert!(
        daemon.stop_via_cli(),
        "daemon must stop cleanly and remove socket"
    );
    assert_eq!(
        fs::read(&target).expect("read symlink target"),
        sentinel,
        "symlink target file must stay untouched"
    );
}

#[test]
fn daemon_serve_locked_custom_store_keeps_loop_gate_disabled_and_serves_status() {
    let dir = TestDaemon::alloc_dir("locked");
    let socket = dir.join("pty.sock");
    let (_, lock_path) = TestDaemon::custom_store_paths(&socket);
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
        .expect("create 0600 custom store lock");
    // SAFETY: `lock_file` is an open valid file descriptor owned by this test.
    let locked = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0, "test must acquire exclusive flock on store lock");

    let mut daemon = TestDaemon::spawn_in(dir, "pty.sock", &[]);
    daemon.assert_stays_not_ready(
        Duration::from_millis(250),
        "locked <socket>.loops.json.lock",
    );
    assert!(
        daemon.stop_via_cli(),
        "daemon must stop cleanly and remove socket"
    );
    drop(lock_file);
}
