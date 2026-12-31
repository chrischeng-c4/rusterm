//! Control commands that need `rustermd` or git do not hold the window
//! (#174, part 3). The stand-in holds the requests, and a hook holds git.
//! Nothing here makes load.

mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use rusterm::daemon_client::requests_of_this_thread;
use serde_json::json;
use support::slow_app::{grid, prompt, wait, App};

const LATE: Duration = Duration::from_secs(2);

/// The window answers a question at once, and asked for nothing itself.
fn goes_on(app: &mut App) {
    prompt("tab.list", || {
        app.ask("tab.list");
    });
}

/// What the thread of the window asked for meanwhile, except for `allowed`.
fn asked_here(body: impl FnOnce(), allowed: &[&str]) -> Vec<String> {
    let before = requests_of_this_thread().len();
    body();
    let mut asked = requests_of_this_thread().split_off(before);
    asked.retain(|op| !allowed.contains(&op.as_str()));
    asked
}

/// What parts 4 of the work still asks for here.
const LAYOUT: [&str; 2] = ["save_layout", "set_auto_nudge"];

#[test]
fn reading_a_tab_does_not_hold_the_window() {
    let mut app = App::open("read");
    app.print(0, "kept");
    app.settle();
    app.daemon.hold(&["tail_lines"], LATE);
    let asked = asked_here(
        || {
            let read = app.start("tab.read", json!({"session_id": 0}));
            app.until_asked("tail_lines");
            goes_on(&mut app);
            let read = app.answer(&read).expect("the lines");
            assert!(read["text"].as_str().unwrap().contains("got-kept"));
            assert_eq!(read["session_id"], 0);
        },
        &LAYOUT,
    );
    assert_eq!(asked, [""; 0]);
}

#[test]
fn a_tab_that_closes_during_a_read_answers() {
    let mut app = App::open("read-closed");
    app.second_tab();
    app.settle();
    app.daemon.hold(&["tail_lines"], LATE);
    let read = app.start("tab.read", json!({"session_id": 1}));
    app.until_asked("tail_lines");
    app.call("tab.close", json!({"session_id": 1}));
    app.daemon.release();
    // The lines or an error, but never no answer.
    let _ = app.answer(&read);
}

#[test]
fn a_send_answers_when_it_is_written() {
    let mut app = App::open("send");
    app.settle();
    app.daemon.hold(&["write_user"], LATE);
    let sent = app.start("tab.send", json!({"session_id": 0, "text": "one"}));
    app.until_asked("write_user");
    goes_on(&mut app);
    assert!(sent.try_recv().is_err(), "answered before it was written");
    app.daemon.release();
    let sent = app.answer(&sent).expect("sent");
    assert_eq!((&sent["sent"], &sent["bytes"]), (&json!(true), &json!(4)));
    app.print(0, "end");
    let lines = app.direct.tail_lines(0, 20).expect("tail");
    assert_eq!(lines.iter().filter(|l| *l == "got-one").count(), 1);
}

#[test]
fn a_send_to_a_rustermd_that_ends_says_so() {
    let mut app = App::open("send-gone");
    app.settle();
    app.daemon.hold(&["write_user"], LATE);
    let sent = app.start("tab.send", json!({"session_id": 0, "text": "one"}));
    app.until_asked("write_user");
    app.daemon.server.shutdown();
    app.daemon.release();
    let error = app.answer(&sent).expect_err("not written");
    assert!(error.contains("failed to write to terminal"), "{error}");
}

#[test]
fn a_message_says_whether_it_was_delivered() {
    let mut app = App::open("message");
    app.settle();
    app.daemon.hold(&["write_user"], LATE);
    let sent = app.start("msg.send", json!({"to": "0", "message": "hello"}));
    app.until_asked("write_user");
    goes_on(&mut app);
    assert!(sent.try_recv().is_err(), "answered before it was written");
    app.daemon.release();
    let sent = app.answer(&sent).expect("sent");
    assert_eq!(sent["deliveries"][0]["status"], "delivered");
    let history = app.ask("msg.history");
    assert_eq!(history["messages"][0]["status"], "delivered");
}

struct Folder(std::path::PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("rt-control-{}-{tag}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).expect("folder");
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(folder: &Path, args: &[&str]) {
    let done = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("git");
    assert!(done.status.success(), "{done:?}");
}

/// A repository whose checkout waits until `go` is there.
fn slow_repo(folder: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let repo = folder.join("repo");
    std::fs::create_dir(&repo).expect("folder");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let hook = repo.join(".git/hooks/post-checkout");
    let (go, here) = (folder.join("go"), folder.join("here"));
    let script = format!(
        "#!/bin/sh\n: > '{}'\nn=0\nwhile [ ! -e '{}' ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n+1)); done\n",
        here.display(),
        go.display()
    );
    std::fs::create_dir_all(hook.parent().unwrap()).expect("folder");
    std::fs::write(&hook, script).expect("hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("mode");
    std::fs::canonicalize(repo).expect("path")
}

#[test]
fn a_new_worktree_does_not_hold_the_window_and_opens_in_its_workspace() {
    let mut app = App::open("worktree");
    let folder = Folder::new("worktree");
    let repo = slow_repo(&folder.0);
    app.call(
        "workspace.create",
        json!({"folder": repo, "name": "work", "select": true}),
    );
    app.settle();
    let open = app.start("tab.open", json!({"worktree": "topic", "focus": false}));
    let here = folder.0.join("here");
    wait(&mut app.harness, "git", |_| here.exists());
    goes_on(&mut app);
    // The user goes to another workspace meanwhile, and the order changes.
    app.call("workspace.select", json!({"workspace": 0}));
    app.call(
        "workspace.move",
        json!({"workspace": "work", "to_index": 0}),
    );
    std::fs::write(folder.0.join("go"), "").expect("go");
    let opened = app.answer(&open).expect("opened");
    assert_eq!(opened["workspace"], "work");
    assert_eq!(opened["branch"], "topic");
    let tabs = app.ask("tab.list");
    let tabs = tabs["tabs"].as_array().unwrap();
    let tab = tabs
        .iter()
        .find(|tab| tab["session_id"] == opened["session_id"])
        .expect("the tab");
    assert_eq!(tab["workspace"], "work");
}

#[test]
fn a_shell_that_starts_late_does_not_hold_the_window() {
    let mut app = App::open("start");
    app.settle();
    app.daemon.hold(&["spawn_session"], LATE);
    let before = app.daemon.asked("spawn_session", None);
    let asked = asked_here(
        || {
            let open = app.start("tab.open", json!({"cmd": "hello"}));
            while app.daemon.asked("spawn_session", None) == before {
                app.harness.take_wake(Duration::from_millis(5));
            }
            goes_on(&mut app);
            let opened = app.answer(&open).expect("opened");
            assert_eq!(opened["session_id"], 1);
        },
        &LAYOUT,
    );
    assert_eq!(asked, [""; 0]);
    wait(&mut app.harness, "the command", |h| {
        grid(h, 1).contains("got-hello")
    });
}

#[test]
fn a_workspace_that_is_gone_gets_no_tab() {
    let mut app = App::open("gone-workspace");
    let folder = Folder::new("gone");
    let repo = slow_repo(&folder.0);
    let made = app.call(
        "workspace.create",
        json!({"folder": repo, "name": "work", "select": true}),
    );
    app.settle();
    let open = app.start("tab.open", json!({"worktree": "topic"}));
    let here = folder.0.join("here");
    wait(&mut app.harness, "git", |_| here.exists());
    // Closing its last tab closes the workspace.
    app.call("tab.close", json!({"session_id": made["session_id"]}));
    let left = app.ask("workspace.list");
    let left = left["workspaces"].as_array().unwrap();
    assert!(!left.iter().any(|w| w["name"] == "work"), "{left:?}");
    std::fs::write(folder.0.join("go"), "").expect("go");
    let error = app.answer(&open).expect_err("no workspace");
    assert!(error.contains("workspace"), "{error}");
    let tabs = app.ask("tab.list");
    assert_eq!(tabs["tabs"].as_array().unwrap().len(), 1, "{tabs}");
}
