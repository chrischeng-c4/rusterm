//! The Tab Inspector (#63) in the window, with real shells and OSC 7501
//! reports.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine;
use rusterm::Launch;
use serde_json::{json, Value};
use support::{sh, Scratch, Window, PATIENCE};
use surface_app::{Key, Modifiers};

const WIDE: (f32, f32) = (1280., 800.);
const NARROW: (f32, f32) = (900., 800.);

fn report(body: &str) -> String {
    format!("printf '\\033]7501;{body}\\033\\\\'")
}

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

fn wide(script: &str) -> Window {
    let mut window = Window::sh(script);
    window.resize(WIDE.0, WIDE.1);
    window
}

/// Whether the node `id` is under the node `root`.
fn inside(window: &Window, root: &str, id: &str) -> bool {
    let dom = window.runtime().dom();
    let (Some(root), Some(node)) = (dom.by_id(root), dom.by_id(id)) else {
        return false;
    };
    let mut left = vec![root];
    while let Some(next) = left.pop() {
        for child in dom.children(next) {
            if child == node {
                return true;
            }
            left.push(child);
        }
    }
    false
}

fn open(window: &mut Window) {
    window.press("inspector-toggle-btn");
    assert!(window.has("inspector-pane"), "{}", window.texts());
}

/// Every node under `root` stays between its left and its right edge.
#[track_caller]
fn assert_within(window: &Window, root: &str) {
    let dom = window.runtime().dom();
    let layout = window.runtime().computed().expect("a layout");
    let top = dom.by_id(root).unwrap_or_else(|| panic!("no {root}"));
    let outer = layout.nodes[top.index()].bounds;
    let mut left = vec![top];
    while let Some(next) = left.pop() {
        for child in dom.children(next) {
            let at = layout.nodes[child.index()].bounds;
            assert!(
                at.width == 0.
                    || (at.x >= outer.x - 0.5 && at.x + at.width <= outer.x + outer.width + 0.5),
                "{:?} at {at:?} leaves {root} at {outer:?}",
                dom.get(child).unwrap().name()
            );
            left.push(child);
        }
    }
}

#[test]
fn the_button_and_command_i_open_and_close_the_panel_and_resize_the_terminal() {
    let mut window = wide("while read x; do stty size; done");
    assert!(!window.has("inspector-pane"), "closed at first");
    let closed = window
        .until("a grid", |grid| grid.columns() > 100)
        .columns();

    open(&mut window);
    let opened = window
        .until("a narrower grid", |grid| grid.columns() < closed)
        .columns();
    assert!(closed - opened >= 40, "{closed} then {opened}");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.enter();
    window.see(&format!(" {opened}"));

    window.press("inspector-close-btn");
    assert!(!window.has("inspector-pane"));
    window.until("the old width", |grid| grid.columns() == closed);
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));

    window.chord("i");
    assert!(window.has("inspector-pane"), "⌘I opens it");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.chord("i");
    assert!(!window.has("inspector-pane"), "⌘I closes it");
    assert!(window.texts().contains("Inspector\n"), "the shortcut bar");
}

#[test]
fn the_context_row_keeps_path_branch_and_button_and_the_rest_is_in_the_panel() {
    let blocked = report(&format!(
        "state=blocked:app=claude-code:kind=permission:title={}:msg={}:progress=72",
        b64("Fix rounding drift"),
        b64("Allow running cargo test?")
    ));
    let sub = report("id=lint:state=working");
    let mut window = wide(&format!("stty -echo; {blocked}; {sub}; read a"));
    window.wait("the report", |w| w.texts().contains("1 waiting"));
    window.settle(Duration::from_millis(300));
    for gone in [
        "info-agent",
        "info-auto-nudge",
        "info-status",
        "osc7501-kind",
        "info-task-summary",
        "osc7501-subtasks",
    ] {
        assert!(
            !inside(&window, "info", gone),
            "{gone} is in the context row"
        );
    }
    assert!(inside(&window, "info", "inspector-toggle-btn"));

    open(&mut window);
    for id in [
        "info-agent",
        "info-agent-icon",
        "inspector-status",
        "osc7501-kind",
        "info-task-summary",
        "osc7501-progress",
        "osc7501-subtasks",
        "info-auto-nudge",
        "inspector-close-btn",
    ] {
        assert!(
            inside(&window, "inspector-pane", id),
            "no {id}:\n{}",
            window.texts()
        );
    }
    assert_eq!(window.name("inspector-status"), "Waiting for permission");
    assert_eq!(window.name("inspector-status-time"), "now");
    assert_eq!(
        window.name("inspector-status-detail"),
        "Allow running cargo test?"
    );
    assert_eq!(window.name("info-agent"), "claude");
    assert!(window.texts().contains("Fix rounding drift\n"));
    assert!(window.texts().contains("72%"));
    assert!(window.texts().contains("1 running"));
    // The sections of #539 (replacing the #64 page bar).
    assert!(inside(
        &window,
        "inspector-pane",
        "inspector-section-overview"
    ));
    assert!(inside(
        &window,
        "inspector-pane",
        "inspector-section-processes"
    ));
    assert!(inside(
        &window,
        "inspector-pane",
        "inspector-section-questions"
    ));
    // The pull request of #65 and the start of #75.
    for absent in ["inspector-pr-line", "inspector-start-claude"] {
        assert!(!window.has(absent), "{absent}");
    }
}

#[test]
fn a_shell_gets_no_status_line_and_changes_with_its_agent() {
    let working = report(&format!(
        "state=working:app=claude-code:title={}",
        b64("Run the tests")
    ));
    let clear = report("state=clear");
    let mut window = wide(&format!(
        "stty -echo; read a; {working}; read b; {clear}; read c"
    ));
    open(&mut window);
    assert_eq!(window.name("info-agent"), "shell");
    assert!(!window.has("inspector-status"), "no report, no state");
    assert!(!window.texts().contains("TASK"), "no empty heading");

    window.enter();
    window.wait("the agent", |w| w.has("inspector-status"));
    assert_eq!(window.name("inspector-status"), "Running");
    assert_eq!(window.name("info-agent"), "claude");
    assert!(window.has("info-task-summary"));

    window.enter();
    window.wait("the shell again", |w| !w.has("inspector-status"));
    assert_eq!(window.name("info-agent"), "shell");
    assert!(!window.has("info-task-summary"));
}

#[test]
fn a_narrow_window_hides_the_panel_and_keeps_the_choice() {
    let mut window = wide("read a");
    open(&mut window);
    window.resize(NARROW.0, NARROW.1);
    assert!(!window.has("inspector-pane"), "900 px auto-collapses");
    assert_eq!(window.name("inspector-toggle-btn"), "Toggle Inspector");
    // In narrow mode, Cmd+I opens the temporary overlay without losing the wide choice.
    window.chord("i");
    assert!(window.has("inspector-pane"), "overlay opens on Cmd+I");
    assert!(window.has("inspector-return-btn"));
    window.press("inspector-return-btn");
    assert!(!window.has("inspector-pane"), "overlay closes on Return");
    window.resize(WIDE.0, WIDE.1);
    assert!(window.has("inspector-pane"), "back when there is room");
    assert_eq!(window.name("inspector-toggle-btn"), "Toggle Inspector");
}

#[test]
fn a_large_font_hides_the_panel() {
    let mut window = wide("read a");
    open(&mut window);
    for _ in 0..15 {
        window.chord("=");
    }
    assert!(!window.has("inspector-pane"), "28 px at 1280 px");
    window.chord("0");
    assert!(window.has("inspector-pane"));
}

#[test]
fn another_tab_changes_the_panel() {
    let working = report(&format!(
        "state=working:app=claude-code:title={}",
        b64("First tab task")
    ));
    let mut window = Window::tabs(&[&format!("{working}; read a"), "read b"]);
    window.resize(WIDE.0, WIDE.1);
    open(&mut window);
    window.wait("the first task", |w| w.has("info-task-summary"));
    window.chord("t");
    window.wait("the new tab", |w| !w.has("info-task-summary"));
    assert!(window.has("inspector-pane"), "one choice for all tabs");
    assert!(!window.has("inspector-status"));
    window.press("session-0");
    assert!(window.has("info-task-summary"));
    assert_eq!(window.name("inspector-status"), "Running");
}

#[test]
fn long_text_stays_in_the_panel_at_1280() {
    // As long as a report can be: 192 bytes.
    let title = format!("{} {}", "W".repeat(60), "長".repeat(40));
    let long = report(&format!(
        "state=blocked:app=claude-code:kind=question:title={}:msg={}:progress=40",
        b64(&title),
        b64(&"m".repeat(300))
    ));
    let (_scratch, root) = scratch("long");
    let repo = root.join(format!("{}/{}", "d".repeat(80), "e".repeat(80)));
    std::fs::create_dir_all(&repo).unwrap();
    let branch = format!("feat/{}", "b".repeat(90));
    git(&repo, &["init", "-q", "-b", &branch]);
    git(&repo, &["commit", "-qm", "first", "--allow-empty"]);
    let file = root.join("workspaces.json");
    put(&file, &saved(&repo, true));
    let mut window = keeping(&file, &format!("{long}; read a"));
    window.wait("the report", |w| w.has("info-task-summary"));

    assert!(window.texts().contains("WWW…\n") || window.texts().contains("WW…\n"));
    assert_within(&window, "inspector-pane");
    assert_within(&window, "info");
    assert_within(&window, "main");
}

#[test]
fn a_kept_task_with_line_breaks_and_controls_is_one_line() {
    let (_scratch, root) = scratch("controls");
    let file = root.join("workspaces.json");
    let mut kept = saved(&root, true);
    kept["workspaces"][0]["tabs"][0]["task_summary"] =
        json!("first\nsecond\r\n\tthird \u{1b}[31mred\u{7}");
    put(&file, &kept);
    let mut window = keeping(&file, "read a");
    window.wait("the kept task", |w| w.has("info-task-summary"));
    assert_eq!(
        window.name("info-task-summary"),
        "first second third [31mred"
    );
    assert_within(&window, "inspector-pane");
}

fn scratch(test: &str) -> (Scratch, PathBuf) {
    let scratch = Scratch::new(test);
    let path = std::fs::canonicalize(&scratch.0).unwrap();
    (scratch, path)
}

fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("/usr/bin/git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

fn saved(folder: &Path, inspector: bool) -> Value {
    let folder = folder.to_str().unwrap();
    let mut value = json!({
        "version": 1,
        "selected": 0,
        "workspaces": [{
            "name": "home",
            "folder": null,
            "selected": 0,
            "tabs": [{ "folder": folder }],
        }],
    });
    if inspector {
        value["inspector_open"] = json!(true);
    }
    value
}

fn put(file: &Path, value: &Value) {
    std::fs::write(file, serde_json::to_vec(value).unwrap()).unwrap();
}

fn keeping(file: &Path, script: &str) -> Window {
    let script = script.to_owned();
    let mut window = Window::keeping(
        move || {
            Ok(Launch {
                options: sh(&script),
                fallback: false,
            })
        },
        file.to_path_buf(),
    );
    window.resize(WIDE.0, WIDE.1);
    window
}

#[track_caller]
fn wait_file(file: &Path, what: &str, done: impl Fn(&Value) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let value = std::fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if value.as_ref().is_some_and(&done) {
            return;
        }
        assert!(Instant::now() < deadline, "not saved: {what}: {value:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_open_panel_is_kept_over_a_restart_and_an_old_file_means_closed() {
    let (_scratch, root) = scratch("inspector-saved");
    let file = root.join("workspaces.json");
    put(&file, &saved(&root, false));
    let mut window = keeping(&file, "read a");
    assert!(!window.has("inspector-pane"), "an old file: closed");
    open(&mut window);
    wait_file(&file, "open", |v| v["inspector_open"] == true);
    drop(window);

    let mut window = keeping(&file, "read a");
    assert!(window.has("inspector-pane"), "open again after a restart");
    window.press("inspector-close-btn");
    wait_file(&file, "closed", |v| v.get("inspector_open").is_none());
}

#[test]
fn the_changes_line_counts_a_repository_and_is_absent_elsewhere() {
    let (_scratch, root) = scratch("changes");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "first"]);
    std::fs::write(repo.join("a.txt"), "one\nthree\nfour\n").unwrap();
    let file = root.join("workspaces.json");
    put(&file, &saved(&repo, true));
    let mut window = keeping(&file, "read a");
    window.wait("the changes", |w| w.has("inspector-changes"));
    assert_eq!(window.name("inspector-changes"), "1 file +2 -1");
    drop(window);

    let plain = root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    put(&file, &saved(&plain, true));
    let mut window = keeping(&file, "read a");
    window.settle(Duration::from_millis(700));
    assert!(window.has("inspector-pane"));
    assert!(!window.has("inspector-changes"));
    assert!(!window.texts().contains("CHANGES"));
}

#[test]
fn escape_stays_with_the_program() {
    let mut window = wide("read a");
    open(&mut window);
    assert_ne!(
        window.key(Key::Escape, Modifiers::default()),
        support::Routed::Shortcut
    );
}

#[test]
fn a_narrow_window_shows_the_shortcuts_of_the_narrow_artboard() {
    let mut window = Window::sh("read a");
    window.resize(1000., 800.);
    for hint in ["⌘T", "⌘← →", "⌘P", "⌘1-9", "⌘J", "⌘F", "⌘I"] {
        assert!(window.texts().lines().any(|line| line == hint), "{hint}");
    }
    window.resize(900., 800.);
    let texts = window.texts();
    for hint in ["⌘T", "⌘P", "⌘J", "⌘I", "Inspector"] {
        assert!(texts.lines().any(|line| line == hint), "{hint}: {texts}");
    }
    for hint in ["⌘← →", "⌘1-9", "⌘F"] {
        assert!(!texts.lines().any(|line| line == hint), "{hint}: {texts}");
    }
}
