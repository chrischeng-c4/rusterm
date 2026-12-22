//! A workspace on `<repo>/main`: its name, its layout and where worktrees go
//! (#202, `docs/worktree-layout.md`).
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rusterm::control::send_request;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rusterm-ctl-it-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(fs::canonicalize(&dir).expect("canonicalize temp dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo(dir: &Path, branch: &str) {
    fs::create_dir_all(dir).expect("mkdir repo");
    run_git(dir, &["init", "-b", branch]);
    fs::write(dir.join("README.md"), "hello\n").expect("write README");
    run_git(dir, &["add", "README.md"]);
    run_git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ],
    );
}

struct ControlWindow {
    harness: Harness,
    socket: PathBuf,
}

impl ControlWindow {
    fn open(label: &str, file: Option<PathBuf>) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!(
            "/tmp/rusterm-ctl-it-{label}-{}-{n}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    opts.inherit_env = false;
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                file,
                sock_for_app,
            )
        });
        Self { harness, socket }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let sock = self.socket.clone();
        let method = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let res = send_request(&sock, &method, params);
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(res) = rx.try_recv() {
                return res;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for control RPC response"
            );
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn rpc_ok(&mut self, method: &str, params: Value) -> Value {
        self.rpc(method, params)
            .unwrap_or_else(|err| panic!("RPC {method} failed: {err}"))
    }

    fn wait_screen_contains(&mut self, session_id: u64, needle: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last_text = String::new();
        while Instant::now() < deadline {
            let res = self.rpc_ok("tab.read", json!({ "session_id": session_id, "lines": 80 }));
            let text = res["text"].as_str().unwrap_or("").to_owned();
            if text.contains(needle) {
                return res;
            }
            last_text = text;
            self.harness.take_wake(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for session {session_id} screen to contain {needle:?};\nlast screen:\n{last_text}"
        );
    }
}

fn made(tmp: &Path, repo: &str, folder: &str) -> PathBuf {
    let dir = tmp.join(repo).join(folder);
    init_repo(&dir, "main");
    dir
}

#[test]
fn a_workspace_on_a_main_folder_is_named_for_the_repo_and_starts_alongside() {
    let tmp = TempDir::new("beside-main");
    let main = made(tmp.path(), "rusterm", "main");
    let mut w = ControlWindow::open("beside-main", None);

    // No name: the repo name, and `alongside` without a setting.
    let created = w.rpc_ok(
        "workspace.create",
        json!({"folder": main.to_string_lossy(), "select": false}),
    );
    assert_eq!(created["name"], "rusterm");
    assert_eq!(created["worktree_layout"], "alongside");

    // A name that was given stays; a layout that was given wins.
    let named = w.rpc_ok(
        "workspace.create",
        json!({"folder": main.to_string_lossy(), "name": "mine", "worktree_layout": "grouped", "select": false}),
    );
    assert_eq!(named["name"], "mine");
    assert_eq!(named["worktree_layout"], "grouped");

    // Clearing the name takes the repo name again; the layout is not touched.
    let cleared = w.rpc_ok("workspace.update", json!({"workspace": "mine", "name": ""}));
    assert_eq!(cleared["name"], "rusterm");
    assert_eq!(cleared["worktree_layout"], "grouped");

    // Another folder keeps today's name and `grouped`.
    let other = made(tmp.path(), "api", "checkout");
    let plain = w.rpc_ok(
        "workspace.create",
        json!({"folder": other.to_string_lossy(), "select": false}),
    );
    assert_eq!(plain["name"], "checkout");
    assert_eq!(plain["worktree_layout"], "grouped");
}

#[test]
fn a_worktree_goes_to_the_same_place_from_the_main_folder_and_from_a_linked_one() {
    let tmp = TempDir::new("beside-place");
    let main = made(tmp.path(), "rusterm", "main");
    let mut w = ControlWindow::open("beside-place", None);
    w.rpc_ok(
        "workspace.create",
        json!({"folder": main.to_string_lossy(), "select": true}),
    );

    let first = w.rpc_ok("tab.open", json!({"worktree": "wt-a"}));
    assert_eq!(
        first["path"],
        tmp.path().join("rusterm").join("wt-a").to_str().unwrap()
    );

    // A workspace that starts in the linked worktree uses the same place.
    let linked = tmp.path().join("rusterm").join("wt-a");
    w.rpc_ok(
        "workspace.create",
        json!({"folder": linked.to_string_lossy(), "name": "linked", "worktree_layout": "alongside", "select": true}),
    );
    let second = w.rpc_ok("tab.open", json!({"worktree": "wt-b"}));
    assert_eq!(
        second["path"],
        tmp.path().join("rusterm").join("wt-b").to_str().unwrap()
    );

    // `grouped` from the same main folder keeps `main-wt`.
    w.rpc_ok(
        "workspace.create",
        json!({"folder": main.to_string_lossy(), "name": "g", "worktree_layout": "grouped", "select": true}),
    );
    let third = w.rpc_ok("tab.open", json!({"worktree": "wt-c"}));
    assert_eq!(
        third["path"],
        tmp.path()
            .join("rusterm")
            .join("main-wt")
            .join("wt-c")
            .to_str()
            .unwrap()
    );
}
