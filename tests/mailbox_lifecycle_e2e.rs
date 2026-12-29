//! Real control-path integration RED tests for mailbox route lifecycle and
//! non-blocking UI / in-lock caller re-verification (#502).
//!
//! Uses only isolated `0700` temp dirs under `tests/support/home.rs`, short
//! `/tmp/rml-<pid>-<seq>` socket dirs, synthetic `/bin/sh` PTYs, and the
//! compiled `CARGO_BIN_EXE_rusterm` binary (no real HOME, no real agents,
//! no windows, no mocked caller identity).

#[path = "support/home.rs"]
mod home;

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::control::send_request;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const RUST_BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const PATIENCE: Duration = Duration::from_secs(15);
const UI_RESPONSIVE_BUDGET: Duration = Duration::from_secs(3);

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = home::home();
        for _ in 0..1000 {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("mb-lc-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .expect("chmod 0700 temp dir");
                    return Self(dir);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn sub_private(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).expect("mkdir private sub");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 0700 sub");
        path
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

struct SocketDir(PathBuf);

impl SocketDir {
    fn new() -> Self {
        for _ in 0..1000 {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/rml-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .expect("chmod 0700 socket dir");
                    return Self(dir);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique socket dir attempts");
    }

    fn socket_path(&self) -> PathBuf {
        self.0.join("c.sock")
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

/// RAII exclusive `flock(LOCK_EX)` guard on the mailbox lock file so a failure
/// or panic always releases the lock cleanly.
struct FileLockGuard(File);

impl FileLockGuard {
    fn lock_exclusive(path: &Path) -> Self {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(false)
            .open(path)
            .unwrap_or_else(|e| panic!("open lock file {}: {e}", path.display()));
        // SAFETY: `file` owns an open fd.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(
            rc,
            0,
            "failed to acquire exclusive test flock on {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        Self(file)
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` owns an open fd.
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

struct CmdResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

struct PendingCmd {
    dir: PathBuf,
    seq: u64,
}

impl PendingCmd {
    fn status_path(&self) -> PathBuf {
        self.dir.join(format!("status.{}", self.seq))
    }

    fn wait(self, win: &mut ControlWindow) -> CmdResult {
        let status_path = self.status_path();
        let deadline = Instant::now() + PATIENCE;
        while !status_path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for tab command {} in {}",
                self.seq,
                self.dir.display()
            );
            win.harness.take_wake(Duration::from_millis(20));
        }
        let code_str = fs::read_to_string(&status_path).expect("read status");
        let exit_code = code_str.trim().parse::<i32>().expect("parse exit code");
        let stdout =
            fs::read_to_string(self.dir.join(format!("stdout.{}", self.seq))).unwrap_or_default();
        let stderr =
            fs::read_to_string(self.dir.join(format!("stderr.{}", self.seq))).unwrap_or_default();
        CmdResult {
            exit_code,
            stdout,
            stderr,
        }
    }
}

struct TabSideChannel {
    dir: PathBuf,
    seq: u64,
}

impl TabSideChannel {
    fn new(root: &TempDir, name: &str) -> Self {
        Self {
            dir: root.sub_private(name),
            seq: 0,
        }
    }

    fn script(&self) -> String {
        let dir = self.dir.to_string_lossy();
        format!(
            "echo ready > '{dir}/ready'; \
             while true; do \
               if [ -f '{dir}/quit' ]; then exit 0; fi; \
               if [ -f '{dir}/next' ]; then \
                 seq=$(cat '{dir}/next'); \
                 rm -f '{dir}/next'; \
                 sh '{dir}/cmd.'\"$seq\" < '{dir}/stdin.'\"$seq\" > '{dir}/stdout.'\"$seq\" 2> '{dir}/stderr.'\"$seq\"; \
                 rc=$?; \
                 printf '%s' \"$rc\" > '{dir}/status.'\"$seq\".tmp; \
                 mv '{dir}/status.'\"$seq\".tmp '{dir}/status.'\"$seq\"; \
               fi; \
               sleep 0.02; \
             done"
        )
    }

    fn start_in_tab(&mut self, shell_cmd: &str, stdin_bytes: &[u8]) -> PendingCmd {
        self.seq += 1;
        let seq = self.seq;
        fs::write(self.dir.join(format!("cmd.{seq}")), shell_cmd).expect("write tab cmd");
        fs::write(self.dir.join(format!("stdin.{seq}")), stdin_bytes).expect("write tab stdin");
        let next_tmp = self.dir.join("next.tmp");
        let next_path = self.dir.join("next");
        fs::write(&next_tmp, seq.to_string()).expect("write next.tmp");
        fs::rename(&next_tmp, &next_path).expect("publish next");
        PendingCmd {
            dir: self.dir.clone(),
            seq,
        }
    }

    fn run_in_tab(
        &mut self,
        win: &mut ControlWindow,
        shell_cmd: &str,
        stdin_bytes: &[u8],
    ) -> CmdResult {
        self.start_in_tab(shell_cmd, stdin_bytes).wait(win)
    }

    fn stop(&self) {
        let _ = fs::write(self.dir.join("quit"), "1");
    }
}

struct ControlWindow {
    harness: Harness,
    socket: PathBuf,
    _socket_dir: SocketDir,
}

impl ControlWindow {
    fn open(store_file: PathBuf) -> Self {
        let socket_dir = SocketDir::new();
        let socket = socket_dir.socket_path();
        let sock_for_app = socket.clone();
        let mut harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    opts.alone();
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(store_file),
                sock_for_app,
            )
        });
        harness.draw();
        let deadline = Instant::now() + PATIENCE;
        while !socket.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for control socket {}",
                socket.display()
            );
            harness.take_wake(Duration::from_millis(10));
        }
        Self {
            harness,
            socket,
            _socket_dir: socket_dir,
        }
    }

    fn rpc_within(
        &mut self,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, String> {
        let sock = self.socket.clone();
        let method_for_thread = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let res = send_request(&sock, &method_for_thread, params);
            let _ = tx.send(res);
        });
        let started = Instant::now();
        let deadline = started + budget;
        loop {
            if let Ok(res) = rx.try_recv() {
                let elapsed = started.elapsed();
                if elapsed >= budget {
                    return Err(format!(
                        "control RPC {method} replied after {elapsed:?}, exceeding budget {budget:?}"
                    ));
                }
                return res;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for control RPC {method} within {budget:?}"
                ));
            }
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn rpc_ok(&mut self, method: &str, params: Value) -> Value {
        self.rpc_within(method, params, PATIENCE)
            .unwrap_or_else(|err| panic!("RPC {method} failed: {err}"))
    }

    fn wait_file(&mut self, path: &Path) {
        let deadline = Instant::now() + PATIENCE;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            self.harness.take_wake(Duration::from_millis(20));
        }
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn lookup_tab_id(win: &mut ControlWindow, session_id: u64) -> String {
    let list = win.rpc_ok("tab.list", json!({}));
    let tabs = list["tabs"].as_array().expect("tab.list tabs array");
    let found = tabs
        .iter()
        .find(|t| t["session_id"].as_u64() == Some(session_id))
        .unwrap_or_else(|| panic!("session {session_id} not found in tab.list: {list}"));
    found["tab_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no tab_id for session {session_id}: {found}"))
        .to_owned()
}

fn attach_side_channel(
    win: &mut ControlWindow,
    temp: &TempDir,
    label: &str,
    session_id: u64,
) -> TabSideChannel {
    let ch = TabSideChannel::new(temp, label);
    win.rpc_ok(
        "tab.send",
        json!({ "session_id": session_id, "text": format!("{}\n", ch.script()) }),
    );
    win.wait_file(&ch.dir.join("ready"));
    ch
}

fn open_named_tab(
    win: &mut ControlWindow,
    temp: &TempDir,
    label: &str,
) -> (u64, String, TabSideChannel) {
    let work = temp.sub_private(&format!("work-{label}"));
    let opened = win.rpc_ok("tab.open", json!({ "cwd": work.to_string_lossy() }));
    let sid = opened["session_id"].as_u64().expect("session_id");
    let tab_id = lookup_tab_id(win, sid);
    let ch = attach_side_channel(win, temp, &format!("ch-{label}"), sid);
    (sid, tab_id, ch)
}

#[test]
fn removed_tab_cannot_receive_or_be_hijacked_by_same_name_after_reopen() {
    let temp = TempDir::new("removed-tab");
    let store_file = temp.0.join("workspaces.json");
    let mut win1 = ControlWindow::open(store_file.clone());
    let (sid_a, id_a, mut ch_a) = open_named_tab(&mut win1, &temp, "a");
    let (sid_b, id_b, ch_b) = open_named_tab(&mut win1, &temp, "b");

    win1.rpc_ok(
        "tab.rename",
        json!({ "session_id": sid_b, "session_name": "worker" }),
    );
    let send_warm = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key lc-warm-1 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let warm_res = ch_a.run_in_tab(&mut win1, &send_warm, b"warm-before-close");
    assert_eq!(warm_res.exit_code, 0, "stderr='{}'", warm_res.stderr);

    // Hard-close Tab B via real control RPC.
    ch_b.stop();
    win1.rpc_ok("tab.close", json!({ "session_id": sid_b, "force": true }));

    // Open a brand new Tab C with the SAME name "worker".
    let (sid_c, _id_c, mut ch_c) = open_named_tab(&mut win1, &temp, "c");
    win1.rpc_ok(
        "tab.rename",
        json!({ "session_id": sid_c, "session_name": "worker" }),
    );

    // Sending to removed Tab B's UUID must be refused (not accepted or redirected to Tab C).
    let send_dead = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key lc-dead-1 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let dead_res = ch_a.run_in_tab(&mut win1, &send_dead, b"must-not-deliver-to-closed");
    assert_ne!(
        dead_res.exit_code, 0,
        "sending to force-closed tab {id_b} must fail; stdout='{}' stderr='{}'",
        dead_res.stdout, dead_res.stderr
    );

    // Tab C must NOT receive any letter addressed to removed Tab B.
    let read_c = format!(
        "RUSTERM_SOCKET={} {} mail read --limit 10 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let c_res = ch_c.run_in_tab(&mut win1, &read_c, b"");
    assert_eq!(c_res.exit_code, 0, "stderr='{}'", c_res.stderr);
    let c_json: Value = serde_json::from_str(c_res.stdout.trim()).expect("Tab C read JSON");
    assert_eq!(
        c_json["letters"].as_array().map(Vec::len),
        Some(0),
        "same-name Tab C must not hijack Tab B's mail: {c_json}"
    );

    // Wait for workspaces.json to record Tab A before reopening.
    let deadline = Instant::now() + PATIENCE;
    while !fs::read_to_string(&store_file).is_ok_and(|t| t.contains(&id_a)) {
        assert!(Instant::now() < deadline, "timed out persisting Tab A");
        win1.harness.take_wake(Duration::from_millis(20));
    }
    ch_a.stop();
    ch_c.stop();
    drop(win1);

    // Reopen window from persisted workspaces.json: removed Tab B must stay closed.
    // Explicitly focus sender Tab A so its shell starts (Tab C was selected at close).
    let mut win2 = ControlWindow::open(store_file);
    let list2 = win2.rpc_ok("tab.list", json!({}));
    assert!(
        list2["tabs"]
            .as_array()
            .expect("reopened tabs")
            .iter()
            .any(|t| t["tab_id"].as_str() == Some(id_a.as_str())),
        "Tab A {id_a} missing after reopen: {list2}"
    );
    win2.rpc_ok("tab.focus", json!({ "session_id": id_a }));
    let start_deadline = Instant::now() + PATIENCE;
    let sid_a2 = loop {
        let list_now = win2.rpc_ok("tab.list", json!({}));
        if let Some(sid) = list_now["tabs"]
            .as_array()
            .expect("reopened tabs")
            .iter()
            .find(|t| t["tab_id"].as_str() == Some(id_a.as_str()))
            .and_then(|t| t["session_id"].as_u64())
        {
            break sid;
        }
        assert!(
            Instant::now() < start_deadline,
            "timed out waiting for sender Tab A {id_a} to acquire a live session after reopen: {list_now}"
        );
        win2.harness.take_wake(Duration::from_millis(20));
    };
    let mut ch_a2 = attach_side_channel(&mut win2, &temp, "ch-a-reopen", sid_a2);

    let send_after = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key lc-dead-2 --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let after_res = ch_a2.run_in_tab(&mut win2, &send_after, b"must-stay-closed");
    assert_ne!(
        after_res.exit_code, 0,
        "reopened window must not resurrect force-closed tab {id_b}; stdout='{}' stderr='{}'",
        after_res.stdout, after_res.stderr
    );

    let _ = sid_a;
    ch_a2.stop();
}

#[test]
fn lock_contention_keeps_ui_responsive_and_rechecks_closed_caller_before_send_or_replay() {
    let temp = TempDir::new("lock-recheck");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(store_file);
    let (sid_a, id_a, mut ch_a) = open_named_tab(&mut win, &temp, "a");
    let (_sid_b, id_b, mut ch_b) = open_named_tab(&mut win, &temp, "b");

    // Seed one keyed letter so `lc-replay-1` exists and the lock file is initialized.
    let replay_body = "synthetic-replay-fixture";
    let seed_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key lc-replay-1 --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let seed_res = ch_a.run_in_tab(&mut win, &seed_cmd, replay_body.as_bytes());
    assert_eq!(seed_res.exit_code, 0, "stderr='{}'", seed_res.stderr);
    let seed_msg_id = serde_json::from_str::<Value>(seed_res.stdout.trim()).expect("seed JSON")
        ["message_id"]
        .as_str()
        .expect("seed message_id")
        .to_owned();

    // Start control-plane handoff recording before holding the lock and launching the replay.
    let expected_params = json!({
        "to": id_b,
        "body": replay_body,
        "key": "lc-replay-1",
    });
    let baseline = rusterm::control::handed_on(&expected_params);

    // Hold the real OS flock on this window's mailbox lock file (released by Drop).
    let lock_path = temp.0.join("mailbox").join("mail.lock");
    let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

    // Launch a keyed replay send from Tab A while the lock is held.
    let pending = ch_a.start_in_tab(&seed_cmd, replay_body.as_bytes());

    // Wait deterministically for the real control request to be handed off to the server
    // without pumping the UI harness, so the 3s UI responsiveness clock starts only after
    // dispatch handoff and pending verification.
    let handoff_deadline = Instant::now() + PATIENCE;
    while rusterm::control::handed_on(&expected_params) <= baseline {
        assert!(
            Instant::now() < handoff_deadline,
            "timed out waiting for control handed_on signal for keyed replay"
        );
        thread::sleep(Duration::from_millis(10));
    }
    // Confirm the replay command has not returned yet (still waiting on the lock).
    assert!(
        !pending.status_path().exists(),
        "replay command finished unexpectedly while mail.lock was still held"
    );

    // While `mail.lock` is still held, UI thread MUST answer `tab.list` in < UI_RESPONSIVE_BUDGET.
    let list_started = Instant::now();
    let list_res = win.rpc_within("tab.list", json!({}), UI_RESPONSIVE_BUDGET);
    let list_elapsed = list_started.elapsed();
    assert!(
        list_res.is_ok() && list_elapsed < UI_RESPONSIVE_BUDGET,
        "UI thread must respond to tab.list within {UI_RESPONSIVE_BUDGET:?} while mail.lock is held (elapsed={list_elapsed:?}): {list_res:?}"
    );

    // Soft-close Tab A (`force: false`) while the lock is held so the PTY stays alive
    // (parked: true, removed from tab.list) without killing the waiting CLI process.
    let close_res = win
        .rpc_within(
            "tab.close",
            json!({ "session_id": sid_a, "force": false }),
            UI_RESPONSIVE_BUDGET,
        )
        .expect("soft-close Tab A while lock is held");
    assert_eq!(
        close_res["parked"], true,
        "soft-close must park Tab A instead of killing it: {close_res}"
    );
    let after_close_list = win
        .rpc_within("tab.list", json!({}), UI_RESPONSIVE_BUDGET)
        .expect("tab.list after soft-close");
    assert!(
        !after_close_list["tabs"]
            .as_array()
            .expect("tabs array")
            .iter()
            .any(|t| t["tab_id"].as_str() == Some(id_a.as_str())),
        "soft-closed Tab A {id_a} must be removed from tab.list: {after_close_list}"
    );

    // Release the lock within the soft-close grace window; the waiting CLI must return
    // an explicit caller/Forbidden refusal (exit 1, NOT EOF/timeout/killed signal).
    drop(lock_guard);
    let waiting_res = pending.wait(&mut win);
    let waiting_combined =
        format!("{}\n{}", waiting_res.stdout, waiting_res.stderr).to_ascii_lowercase();
    assert_eq!(
        waiting_res.exit_code, 1,
        "waiting replay must return explicit exit 1 refusal (not killed/EOF/timeout); stdout='{}' stderr='{}'",
        waiting_res.stdout, waiting_res.stderr
    );
    assert!(
        waiting_combined.contains("forbidden")
            || waiting_combined.contains("caller")
            || waiting_combined.contains("closed")
            || waiting_combined.contains("verified")
            || waiting_combined.contains("identity"),
        "expected explicit Forbidden/caller rejection after soft-close, got: {waiting_combined}"
    );

    // Real recipient Tab B must receive only the original single letter.
    let b_read_cmd = format!(
        "RUSTERM_SOCKET={} {} mail read --limit 10 --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let b_read_res = ch_b.run_in_tab(&mut win, &b_read_cmd, b"");
    assert_eq!(b_read_res.exit_code, 0, "stderr='{}'", b_read_res.stderr);
    let b_read_json: Value = serde_json::from_str(b_read_res.stdout.trim()).expect("b read JSON");
    assert_eq!(
        b_read_json["letters"].as_array().map(Vec::len),
        Some(1),
        "Tab B must receive exactly the original single letter: {b_read_json}"
    );
    assert_eq!(
        b_read_json["letters"][0]["summary"]["message_id"].as_str(),
        Some(seed_msg_id.as_str())
    );

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn rename_and_reopen_preserve_stable_tab_id_for_show_and_reply() {
    let temp = TempDir::new("rename-reopen");
    let store_file = temp.0.join("workspaces.json");
    let mut win1 = ControlWindow::open(store_file.clone());
    let (_sid_a, id_a, mut ch_a) = open_named_tab(&mut win1, &temp, "a");
    let (sid_b, id_b, mut ch_b) = open_named_tab(&mut win1, &temp, "b");

    let canary = "LIFECYCLE_RENAME_CANARY_3011";
    let send_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key lc-rm-1 --wants-answer --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let send_res = ch_a.run_in_tab(&mut win1, &send_cmd, canary.as_bytes());
    assert_eq!(send_res.exit_code, 0, "stderr='{}'", send_res.stderr);
    let msg_id = serde_json::from_str::<Value>(send_res.stdout.trim()).expect("send JSON")
        ["message_id"]
        .as_str()
        .expect("message_id")
        .to_owned();

    // Rename Tab B and claim the letter before reopening.
    win1.rpc_ok(
        "tab.rename",
        json!({ "session_id": sid_b, "session_name": "worker-renamed" }),
    );
    let read_cmd = format!(
        "RUSTERM_SOCKET={} {} mail read --limit 10 --key lc-rm-read-1 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let read_res = ch_b.run_in_tab(&mut win1, &read_cmd, b"");
    assert_eq!(read_res.exit_code, 0, "stderr='{}'", read_res.stderr);
    assert!(read_res.stdout.contains(canary));

    let deadline = Instant::now() + PATIENCE;
    while !fs::read_to_string(&store_file).is_ok_and(|t| t.contains(&id_a) && t.contains(&id_b)) {
        assert!(Instant::now() < deadline, "timed out persisting tab ids");
        win1.harness.take_wake(Duration::from_millis(20));
    }
    ch_a.stop();
    ch_b.stop();
    drop(win1);

    let mut win2 = ControlWindow::open(store_file);
    let list2 = win2.rpc_ok("tab.list", json!({}));
    let sid_b2 = list2["tabs"]
        .as_array()
        .expect("tabs")
        .iter()
        .find(|t| t["tab_id"].as_str() == Some(id_b.as_str()))
        .and_then(|t| t["session_id"].as_u64())
        .unwrap_or_else(|| panic!("Tab B {id_b} missing after reopen: {list2}"));
    let mut ch_b2 = attach_side_channel(&mut win2, &temp, "ch-b-reopen", sid_b2);

    let show_cmd = format!(
        "RUSTERM_SOCKET={} {} mail show {} --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&msg_id),
    );
    let show_res = ch_b2.run_in_tab(&mut win2, &show_cmd, b"");
    assert_eq!(show_res.exit_code, 0, "stderr='{}'", show_res.stderr);
    assert!(show_res.stdout.contains(canary));

    ch_b2.stop();
}

#[test]
fn route_rename_and_rename_back_advance_durable_rev_without_new_mail_request() {
    let temp = TempDir::new("durable-rev");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(store_file);
    let (_sid_a, _id_a, mut ch_a) = open_named_tab(&mut win, &temp, "a");
    let (sid_b, id_b, ch_b) = open_named_tab(&mut win, &temp, "b");

    // Warm up the mailbox so mail.sqlite3 and mail_routes exist for Tab B.
    let warm_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key lc-rev-warm --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let warm_res = ch_a.run_in_tab(&mut win, &warm_cmd, b"warm-rev-body");
    assert_eq!(warm_res.exit_code, 0, "stderr='{}'", warm_res.stderr);

    let mailbox_dir = temp.0.join("mailbox");
    let db_path = mailbox_dir.join("mail.sqlite3");
    let read_rev = || -> i64 {
        let wait = rusterm::local_store::LockWait::with_timeout(PATIENCE);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let _guard = rusterm::local_store::StoreLock::acquire_until(
                &mailbox_dir,
                "mail.lock",
                &wait,
                deadline,
            )
            .expect("acquire mail.lock for read_rev");
            let mut engine = match rusterm::local_store::open_engine(
                rusterm::local_store::EngineKind::Rsqlite,
                &db_path,
                true,
            ) {
                Ok(e) => e,
                Err(rusterm::local_store::StoreError::Busy(_)) if Instant::now() < deadline => {
                    drop(_guard);
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(err) => panic!("open mail.sqlite3 failed: {err}"),
            };
            let rows = match engine.query(
                "SELECT rev FROM mail_routes WHERE tab_id = ?1",
                &[rusterm::local_store::SqlValue::Text(id_b.clone())],
            ) {
                Ok(rows) => rows,
                Err(rusterm::local_store::StoreError::Busy(_)) if Instant::now() < deadline => {
                    drop(engine);
                    drop(_guard);
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(err) => panic!("query mail_routes rev failed: {err}"),
            };
            return rows
                .first()
                .and_then(|r| r.first())
                .and_then(rusterm::local_store::SqlValue::as_i64)
                .unwrap_or_else(|| panic!("missing mail_routes row for {id_b}"));
        }
    };

    let rev_before = read_rev();

    // Perform two route changes via real control RPCs with NO subsequent mail.* call.
    win.rpc_ok(
        "tab.rename",
        json!({ "session_id": sid_b, "session_name": "worker-step-1" }),
    );
    win.rpc_ok(
        "tab.rename",
        json!({ "session_id": sid_b, "session_name": "worker-step-2" }),
    );

    let deadline = Instant::now() + PATIENCE;
    let mut rev_after = read_rev();
    while rev_after < rev_before + 2 && Instant::now() < deadline {
        win.harness.take_wake(Duration::from_millis(20));
        rev_after = read_rev();
    }
    assert!(
        rev_after >= rev_before + 2,
        "durable mail_routes.rev must advance at least twice without a new mail.* request (before={rev_before}, after={rev_after})"
    );

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn unnamed_tab_route_does_not_use_numeric_session_id_as_name() {
    let temp = TempDir::new("unnamed-route-name");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(store_file);
    let (_sid_a, _id_a, mut ch_a) = open_named_tab(&mut win, &temp, "a");
    let (sid_b, id_b, ch_b) = open_named_tab(&mut win, &temp, "b");

    let warm_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key unnamed-warm-1 --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let warm_res = ch_a.run_in_tab(&mut win, &warm_cmd, b"warm-unnamed-body");
    assert_eq!(warm_res.exit_code, 0, "stderr='{}'", warm_res.stderr);

    let mailbox_dir = temp.0.join("mailbox");
    let db_path = mailbox_dir.join("mail.sqlite3");
    let wait = rusterm::local_store::LockWait::with_timeout(PATIENCE);
    let deadline = Instant::now() + PATIENCE;
    let route_name = {
        let _guard = rusterm::local_store::StoreLock::acquire_until(
            &mailbox_dir,
            "mail.lock",
            &wait,
            deadline,
        )
        .expect("acquire mail.lock");
        let mut engine = rusterm::local_store::open_engine(
            rusterm::local_store::EngineKind::Rsqlite,
            &db_path,
            true,
        )
        .expect("open mail.sqlite3");
        let rows = engine
            .query(
                "SELECT name FROM mail_routes WHERE tab_id = ?1",
                &[rusterm::local_store::SqlValue::Text(id_b.clone())],
            )
            .expect("query mail_routes name");
        rows.first()
            .and_then(|r| r.first())
            .and_then(rusterm::local_store::SqlValue::as_text)
            .expect("route name")
            .to_owned()
    };

    assert_ne!(
        route_name,
        sid_b.to_string(),
        "unnamed tab route must use display_name instead of temporary numeric session_id"
    );

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn unstarted_known_tab_receives_mail_without_starting_or_changing_focus() {
    let temp = TempDir::new("unstarted-recv");
    let store_file = temp.0.join("workspaces.json");
    let mut win1 = ControlWindow::open(store_file.clone());
    let (sid_a, id_a, mut ch_a) = open_named_tab(&mut win1, &temp, "a");
    let (_sid_b, id_b, ch_b) = open_named_tab(&mut win1, &temp, "b");

    // Select Tab A so that after reopen Tab A is live and Tab B stays unstarted (session_id: null).
    win1.rpc_ok("tab.focus", json!({ "session_id": sid_a }));
    let deadline = Instant::now() + PATIENCE;
    while !fs::read_to_string(&store_file).is_ok_and(|t| t.contains(&id_a) && t.contains(&id_b)) {
        assert!(Instant::now() < deadline, "timed out persisting both tabs");
        win1.harness.take_wake(Duration::from_millis(20));
    }
    ch_a.stop();
    ch_b.stop();
    drop(win1);

    let mut win2 = ControlWindow::open(store_file);
    let before = win2.rpc_ok("tab.list", json!({}));
    let b_before = before["tabs"]
        .as_array()
        .expect("tabs")
        .iter()
        .find(|t| t["tab_id"].as_str() == Some(id_b.as_str()))
        .expect("Tab B must exist after reopen");
    assert!(
        b_before["session_id"].is_null(),
        "Tab B must start unstarted after reopen: {b_before}"
    );
    let sid_a2 = before["tabs"]
        .as_array()
        .expect("tabs")
        .iter()
        .find(|t| t["tab_id"].as_str() == Some(id_a.as_str()))
        .and_then(|t| t["session_id"].as_u64())
        .unwrap_or_else(|| {
            win2.rpc_ok("tab.focus", json!({ "session_id": id_a }));
            let d = Instant::now() + PATIENCE;
            loop {
                let l = win2.rpc_ok("tab.list", json!({}));
                if let Some(s) = l["tabs"]
                    .as_array()
                    .expect("tabs")
                    .iter()
                    .find(|t| t["tab_id"].as_str() == Some(id_a.as_str()))
                    .and_then(|t| t["session_id"].as_u64())
                {
                    break s;
                }
                assert!(Instant::now() < d, "timed out starting sender Tab A");
                win2.harness.take_wake(Duration::from_millis(20));
            }
        });
    let mut ch_a2 = attach_side_channel(&mut win2, &temp, "ch-a-unstarted", sid_a2);

    let send_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key unstarted-ok-1 --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let send_res = ch_a2.run_in_tab(&mut win2, &send_cmd, b"mail-to-unstarted");
    assert_eq!(
        send_res.exit_code, 0,
        "sending to known unstarted tab must succeed; stdout='{}' stderr='{}'",
        send_res.stdout, send_res.stderr
    );

    let after = win2.rpc_ok("tab.list", json!({}));
    let b_after = after["tabs"]
        .as_array()
        .expect("tabs")
        .iter()
        .find(|t| t["tab_id"].as_str() == Some(id_b.as_str()))
        .expect("Tab B after send");
    assert!(
        b_after["session_id"].is_null(),
        "receiving mail must NOT auto-start Tab B: {b_after}"
    );
    let active_after = after["tabs"]
        .as_array()
        .expect("tabs")
        .iter()
        .find(|t| t["active"].as_bool() == Some(true))
        .and_then(|t| t["tab_id"].as_str());
    assert_eq!(
        active_after,
        Some(id_a.as_str()),
        "sending mail must NOT change focused tab"
    );

    ch_a2.stop();
}

#[test]
fn unused_workspace_rename_and_close_never_creates_mailbox_dir_or_db() {
    let temp = TempDir::new("unused-no-db");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(store_file);
    let (sid_a, _id_a, ch_a) = open_named_tab(&mut win, &temp, "a");
    win.rpc_ok(
        "tab.rename",
        json!({ "session_id": sid_a, "session_name": "plain-tab" }),
    );
    ch_a.stop();
    win.rpc_ok("tab.close", json!({ "session_id": sid_a, "force": true }));
    win.harness.take_wake(Duration::from_millis(50));

    assert!(
        !temp.0.join("mailbox").exists(),
        "renaming/closing tabs with no mail request must never create mailbox directory or DB"
    );
}
