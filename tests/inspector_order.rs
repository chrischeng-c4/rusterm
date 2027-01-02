//! Window tests for reordering Tab Inspector sections (#539 PR 3).
//!
//! Uses isolated temporary folders, sockets, and `/bin/sh` only.

#[path = "support/home.rs"]
mod home;

use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::cli::send_request;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface::Rect;
use surface_app::{Event, Key, KeyPress, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const LIMIT: Duration = Duration::from_secs(20);
const WIDE: (f32, f32) = (1280., 800.);
const NARROW: (f32, f32) = (960., 700.);
const AGENT_REPORT: &str = "printf '\\033]7501;state=working:app=claude-code\\033\\\\'";

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rusterm-iord-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn socket_path(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(format!(
        "/tmp/rt-iord-{label}-{}-{n}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn meta() -> Modifiers {
    Modifiers {
        meta: true,
        ..Modifiers::default()
    }
}

fn alt() -> Modifiers {
    Modifiers {
        alt: true,
        ..Modifiers::default()
    }
}

fn sh(script: &str) -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", "/tmp")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
        .env("PS1", "$ ");
    options.alone();
    options
}

fn open_window_with(
    size: (f32, f32),
    file: Option<PathBuf>,
    control: Option<PathBuf>,
    script_for_tab: impl Fn(u64) -> String + Send + Sync + 'static,
) -> Harness {
    let next_tab = Arc::new(AtomicU64::new(0));
    let script_for_tab = Arc::new(script_for_tab);
    let mut harness = Harness::open(size.0, size.1, move |wake| {
        let next_tab = Arc::clone(&next_tab);
        let script_for_tab = Arc::clone(&script_for_tab);
        let launch = move || {
            let script = script_for_tab(next_tab.fetch_add(1, Ordering::Relaxed));
            Ok(Launch {
                options: sh(&script),
                fallback: false,
            })
        };
        let clipboard = Clipboard::memory();
        let wake = move || wake.wake();
        match (file.clone(), control.clone()) {
            (file, Some(sock)) => {
                rusterm::live_app_with_control(wake, launch, clipboard, file, sock)
            }
            (Some(file), None) => rusterm::live_app_at(wake, launch, clipboard, file),
            (None, None) => rusterm::live_app(wake, launch, clipboard),
        }
    });
    harness.draw();
    harness
}

fn open_window(
    size: (f32, f32),
    script: &str,
    file: Option<PathBuf>,
    control: Option<PathBuf>,
) -> Harness {
    let script = script.to_owned();
    open_window_with(size, file, control, move |_| script.clone())
}

fn has(h: &Harness, id: &str) -> bool {
    h.runtime().dom().by_id(id).is_some()
}

fn bounds(h: &Harness, id: &str) -> Rect {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no node {id}"));
    h.runtime().computed().expect("layout").nodes[node.index()].bounds
}

fn center(r: Rect) -> (f32, f32) {
    (r.x + r.width / 2., r.y + r.height / 2.)
}

fn press(h: &mut Harness, id: &str) {
    h.runtime_mut()
        .activate(id)
        .unwrap_or_else(|err| panic!("activate {id}: {err:?}"));
    h.draw();
    h.draw();
}

fn key(h: &mut Harness, k: Key, modifiers: Modifiers) {
    let p = KeyPress::new(k, modifiers);
    if !h.runtime_mut().key(&p).unwrap() {
        h.runtime_mut().shortcut(&p).unwrap();
    }
    h.draw();
    h.draw();
}

fn wait_for(h: &mut Harness, what: &str, mut done: impl FnMut(&Harness) -> bool) {
    let end = Instant::now() + LIMIT;
    while !done(h) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        h.take_wake(Duration::from_millis(20));
        h.draw();
    }
}

fn focus_node(h: &mut Harness, id: &str) {
    h.runtime_mut().queue().focus(id);
    h.runtime_mut().flush().expect("flush focus");
    h.draw();
}

fn focused_id(h: &Harness) -> Option<&str> {
    h.runtime().focused()
}

fn expanded(h: &Harness, id: &str) -> Option<bool> {
    let dom = h.runtime().dom();
    let node = dom.by_id(id)?;
    dom.get(node).ok()?.expanded_state()
}

/// Visual order of Inspector section cards (`overview`, `processes`, `questions`, `messages`).
fn card_order(h: &Harness) -> Vec<&'static str> {
    let dom = h.runtime().dom();
    let computed = h.runtime().computed().expect("layout");
    let mut found: Vec<(f32, &'static str)> = [
        ("overview", "inspector-card-overview"),
        ("processes", "inspector-card-processes"),
        ("questions", "inspector-card-questions"),
        ("messages", "inspector-card-messages"),
    ]
    .into_iter()
    .filter_map(|(name, id)| {
        let node = dom.by_id(id)?;
        let rect = computed.nodes.get(node.index())?.bounds;
        Some((rect.y, name))
    })
    .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, name)| name).collect()
}

enum DragStep {
    Down,
    Move,
    Up,
}

fn pointer_event(h: &mut Harness, x: f32, y: f32, phase: DragStep) {
    let ev = match phase {
        DragStep::Down => Event::PointerDown { x, y },
        DragStep::Move => Event::PointerMove { x, y },
        DragStep::Up => Event::PointerUp { x, y },
    };
    let _ = h.runtime_mut().dispatch(ev);
    h.draw();
    h.draw();
}

fn drag_grip(h: &mut Harness, grip_id: &str, target_y: f32) {
    let (sx, sy) = center(bounds(h, grip_id));
    pointer_event(h, sx, sy, DragStep::Down);
    let mid_y = (sy + target_y) / 2.;
    pointer_event(h, sx, mid_y, DragStep::Move);
    pointer_event(h, sx, target_y, DragStep::Move);
    pointer_event(h, sx, target_y, DragStep::Up);
}

fn wait_saved_order(file: &Path, expected: &[&str]) {
    let end = Instant::now() + LIMIT;
    loop {
        if let Ok(bytes) = std::fs::read(file) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                let got: Vec<&str> = val["inspector_sections"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e["id"].as_str())
                    .collect();
                if got == expected {
                    return;
                }
            }
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for saved order {expected:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn rpc(h: &mut Harness, sock: &Path, method: &str, params: Value) -> Value {
    let sock = sock.to_owned();
    let method_owned = method.to_owned();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(send_request(&sock, &method_owned, params));
    });
    let end = Instant::now() + LIMIT;
    loop {
        if let Ok(res) = rx.try_recv() {
            return res.unwrap_or_else(|e| panic!("rpc {method}: {e}"));
        }
        assert!(Instant::now() < end, "rpc {method} timed out");
        h.take_wake(Duration::from_millis(10));
        h.draw();
    }
}

fn first_caller(h: &mut Harness, sock: &Path) -> (u64, String) {
    let end = Instant::now() + LIMIT;
    loop {
        let tabs = rpc(h, sock, "tab.list", json!({}));
        let tab = &tabs["tabs"][0];
        if let (Some(session), Some(profile)) =
            (tab["session_id"].as_u64(), tab["profile_id"].as_str())
        {
            return (session, profile.to_owned());
        }
        assert!(Instant::now() < end, "shell did not start");
        h.take_wake(Duration::from_millis(20));
        h.draw();
    }
}

fn spawn_ask(sock: &Path, session: u64, profile: &str, home: &Path, question: &str) -> Child {
    let payload = json!({
        "questions": [{
            "name": "Question",
            "question": question,
            "options": [
                {"label": "Keep"},
                {"label": "Archive"}
            ]
        }]
    });
    let mut cmd = Command::new(BIN);
    cmd.alone();
    cmd.args(["ask"])
        .env("RUSTERM_SOCKET", sock)
        .env("RUSTERM_SESSION_ID", session.to_string())
        .env("RUSTERM_PROFILE_ID", profile)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn rusterm ask");
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes());
    child
}

fn ensure_inspector_open(h: &mut Harness) {
    if !has(h, "inspector-pane") {
        key(h, Key::Character("i".into()), meta());
    }
    wait_for(h, "inspector pane", |h| has(h, "inspector-pane"));
}

struct FileWriteCounter {
    stop: Arc<AtomicBool>,
    writes: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FileWriteCounter {
    fn start(file: &Path) -> Self {
        let initial_ino = std::fs::metadata(file).ok().map(|m| m.ino());
        let path = file.to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicU64::new(0));
        let stop_t = Arc::clone(&stop);
        let writes_t = Arc::clone(&writes);
        let handle = std::thread::spawn(move || {
            let mut last = initial_ino;
            while !stop_t.load(Ordering::Relaxed) {
                let now = std::fs::metadata(&path).ok().map(|m| m.ino());
                if now.is_some() && now != last {
                    writes_t.fetch_add(1, Ordering::Relaxed);
                    last = now;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Self {
            stop,
            writes,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.writes.load(Ordering::Relaxed)
    }
}

#[test]
fn drag_down_and_up_reorders_without_changing_until_release_and_saves_once() {
    let scratch = Scratch::new("drag");
    let file = scratch.path().join("workspaces.json");
    let mut h = open_window(
        WIDE,
        &format!("{AGENT_REPORT}; exec cat"),
        Some(file.clone()),
        None,
    );
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
    // Fold Overview so all four cards sit compactly like 539-move.png.
    press(&mut h, "inspector-section-overview");
    let after_fold_bytes = {
        std::thread::sleep(Duration::from_millis(600));
        h.draw();
        std::fs::read(&file).unwrap_or_default()
    };

    // Start dragging Messages up between Overview and Processes, without releasing yet.
    let counter1 = FileWriteCounter::start(&file);
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let proc_bounds = bounds(&h, "inspector-card-processes");
    let target_y = proc_bounds.y + 4.;
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, target_y, DragStep::Move);
    // Nothing changed before release!
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
    assert!(
        has(&h, "inspector-drop-line"),
        "blue insertion line missing"
    );
    assert_eq!(
        std::fs::read(&file).unwrap_or_default(),
        after_fold_bytes,
        "must not save during drag movement"
    );

    // Release commits once.
    pointer_event(&mut h, sx, target_y, DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "messages", "processes", "questions"]
    );
    assert!(!has(&h, "inspector-drop-line"));
    wait_saved_order(&file, &["overview", "messages", "processes", "questions"]);
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    assert_eq!(counter1.finish(), 1, "first drag must save exactly once");

    // Drag Overview down to the end.
    let counter2 = FileWriteCounter::start(&file);
    let msg_b = bounds(&h, "inspector-card-questions");
    drag_grip(
        &mut h,
        "inspector-grip-overview",
        msg_b.y + msg_b.height + 12.,
    );
    assert_eq!(
        card_order(&h),
        vec!["messages", "processes", "questions", "overview"]
    );
    wait_saved_order(&file, &["messages", "processes", "questions", "overview"]);
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    assert_eq!(counter2.finish(), 1, "second drag must save exactly once");
}

#[test]
fn tap_on_grip_does_nothing_and_header_press_still_folds() {
    let mut h = open_window(WIDE, &format!("{AGENT_REPORT}; exec cat"), None, None);
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });
    assert_eq!(expanded(&h, "inspector-section-overview"), Some(true));
    let (gx, gy) = center(bounds(&h, "inspector-grip-overview"));
    pointer_event(&mut h, gx, gy, DragStep::Down);
    pointer_event(&mut h, gx, gy, DragStep::Up);
    assert_eq!(expanded(&h, "inspector-section-overview"), Some(true));
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );

    // Pressing the rest of the header still folds Overview.
    press(&mut h, "inspector-section-overview");
    assert_eq!(expanded(&h, "inspector-section-overview"), Some(false));
}

#[test]
fn release_at_old_place_writes_nothing() {
    let scratch = Scratch::new("same-place");
    let file = scratch.path().join("workspaces.json");
    let mut h = open_window(
        WIDE,
        &format!("{AGENT_REPORT}; exec cat"),
        Some(file.clone()),
        None,
    );
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });
    // Wait for initial file write to settle.
    let end = Instant::now() + LIMIT;
    while !file.exists() {
        assert!(Instant::now() < end, "initial workspaces.json missing");
        h.take_wake(Duration::from_millis(20));
        h.draw();
    }
    std::thread::sleep(Duration::from_millis(400));
    h.draw();
    let before_ino = std::fs::metadata(&file).unwrap().ino();
    let before_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
    let before_bytes = std::fs::read(&file).unwrap();

    // Move Messages out of its slot past the drag threshold (so it is a real
    // drag, not a tap), then bring it back into its own slot and release.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b = bounds(&h, "inspector-card-processes");
    let msg_b = bounds(&h, "inspector-card-messages");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
    assert!(
        has(&h, "inspector-drop-line"),
        "must move far enough to start a real drag"
    );
    pointer_event(&mut h, sx, msg_b.y + msg_b.height / 2., DragStep::Move);
    assert!(!has(&h, "inspector-drop-line"));
    pointer_event(&mut h, sx, msg_b.y + msg_b.height / 2., DragStep::Up);
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    assert_eq!(std::fs::read(&file).unwrap(), before_bytes);
    assert_eq!(std::fs::metadata(&file).unwrap().ino(), before_ino);
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        before_mtime
    );
}

#[test]
fn drag_cancelled_by_escape_tab_switch_close_and_arriving_question() {
    let scratch = Scratch::new("cancel");
    let sock = socket_path("cancel");
    let mut h = open_window(
        WIDE,
        &format!("{AGENT_REPORT}; exec cat"),
        None,
        Some(sock.clone()),
    );
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });
    press(&mut h, "inspector-section-overview");

    // 1. Escape cancels drag.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let ov_b = bounds(&h, "inspector-card-overview");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    key(&mut h, Key::Escape, Modifiers::default());
    assert!(!has(&h, "inspector-drop-line"));
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );

    // 2. Arriving question cancels drag and removes grip on pinned Questions.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    let (session_id, profile_id) = first_caller(&mut h, &sock);
    let mut ask = spawn_ask(&sock, session_id, &profile_id, scratch.path(), "Proceed?");
    wait_for(&mut h, "pinned question", |h| {
        has(h, "inspector-section-questions-badge")
    });
    assert!(!has(&h, "inspector-drop-line"));
    assert!(
        !has(&h, "inspector-grip-questions"),
        "pinned Questions must have no grip"
    );
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["questions", "overview", "processes", "messages"]
    );
    let _ = ask.kill();
    let _ = ask.wait();

    // 3. Closing Inspector cancels drag (dismiss cancellation notice left by killed ask).
    wait_for(&mut h, "notice or question gone", |h| {
        has(h, "ask-notice-dismiss") || !has(h, "inspector-section-questions-badge")
    });
    if has(&h, "ask-notice-dismiss") {
        press(&mut h, "ask-notice-dismiss");
    }
    wait_for(&mut h, "question gone", |h| {
        !has(h, "inspector-section-questions-badge")
    });
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    key(&mut h, Key::Character("i".into()), meta());
    assert!(!has(&h, "inspector-pane"));
    key(&mut h, Key::Character("i".into()), meta());
    assert!(!has(&h, "inspector-drop-line"));
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );

    // 4. Switching tabs cancels drag.
    rpc(&mut h, &sock, "tab.open", json!({ "cwd": "/tmp" }));
    wait_for(&mut h, "second tab", |h| has(h, "session-1"));
    press(&mut h, "session-0");
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    press(&mut h, "session-1");
    press(&mut h, "session-0");
    assert!(!has(&h, "inspector-drop-line"));
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
}

#[test]
fn option_arrow_keys_keep_focus_persist_across_tabs_and_restart_and_ignore_other_mods() {
    let scratch = Scratch::new("keys");
    let file = scratch.path().join("workspaces.json");
    let sock = socket_path("keys");
    let shell_ready = scratch.path().join("shell-ready");
    let agent_script = format!("{AGENT_REPORT}; exec cat");
    let shell_script = format!("touch '{}'; exec cat", shell_ready.display());
    let mut h = open_window_with(WIDE, Some(file.clone()), Some(sock.clone()), move |tab| {
        if tab == 0 {
            agent_script.clone()
        } else {
            shell_script.clone()
        }
    });
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });

    // Focus Messages header and press Option+Up twice.
    focus_node(&mut h, "inspector-section-messages");
    // Other modifiers do nothing.
    key(
        &mut h,
        Key::ArrowUp,
        Modifiers {
            alt: true,
            shift: true,
            ..Modifiers::default()
        },
    );
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );

    key(&mut h, Key::ArrowUp, alt());
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "messages", "questions"]
    );
    assert_eq!(focused_id(&h), Some("inspector-section-messages"));

    key(&mut h, Key::ArrowUp, alt());
    assert_eq!(
        card_order(&h),
        vec!["overview", "messages", "processes", "questions"]
    );
    assert_eq!(focused_id(&h), Some("inspector-section-messages"));

    // Another tab (shell tab: Processes and Questions are hidden) shows the same order.
    rpc(&mut h, &sock, "tab.open", json!({ "cwd": "/tmp" }));
    wait_for(&mut h, "second tab", |h| has(h, "session-1"));
    press(&mut h, "session-1");
    wait_for(&mut h, "shell tab started", |_| shell_ready.exists());
    assert_eq!(card_order(&h), vec!["overview", "messages"]);

    wait_saved_order(&file, &["overview", "messages", "processes", "questions"]);
    drop(h);

    // Restart reads saved order back from workspaces.json.
    let mut h2 = open_window(WIDE, &format!("{AGENT_REPORT}; exec cat"), Some(file), None);
    ensure_inspector_open(&mut h2);
    wait_for(&mut h2, "processes section", |h| {
        has(h, "inspector-section-processes")
    });
    assert_eq!(
        card_order(&h2),
        vec!["overview", "messages", "processes", "questions"]
    );
}

#[test]
fn narrow_overlay_reorders_sections_with_option_arrows() {
    let mut h = open_window(NARROW, &format!("{AGENT_REPORT}; exec cat"), None, None);
    key(&mut h, Key::Character("i".into()), meta());
    wait_for(&mut h, "narrow inspector overlay", |h| {
        has(h, "inspector-pane") && has(h, "inspector-section-processes")
    });
    focus_node(&mut h, "inspector-section-messages");
    key(&mut h, Key::ArrowUp, alt());
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "messages", "questions"]
    );
    assert_eq!(focused_id(&h), Some("inspector-section-messages"));
}

#[test]
fn escape_cancels_drag_with_focus_in_terminal_or_question() {
    let scratch = Scratch::new("esc-focus");
    let sock = socket_path("esc-focus");
    let esc_marker = scratch.path().join("esc-got");
    let ready_marker = scratch.path().join("ready");
    let script = format!(
        "{AGENT_REPORT}; stty raw -echo; touch '{}'; \
         /usr/bin/perl -e 'while (sysread(STDIN, my $b, 1)) {{ \
             if (ord($b) == 27) {{ open my $f, \">>\", $ARGV[0]; print $f \"ESC\\n\"; close $f; }} \
         }}' '{}'",
        ready_marker.display(),
        esc_marker.display()
    );
    let mut h = open_window(WIDE, &script, None, Some(sock.clone()));
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section and raw reader", |h| {
        has(h, "inspector-section-processes") && ready_marker.exists()
    });
    press(&mut h, "inspector-section-overview");
    let (session_id, profile_id) = first_caller(&mut h, &sock);
    let term_input = format!("terminal-input-{session_id}");

    // 1. Focus in terminal: Esc cancels drag and must NOT reach the program.
    focus_node(&mut h, &term_input);
    assert_eq!(focused_id(&h), Some(term_input.as_str()));
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    key(&mut h, Key::Escape, Modifiers::default());
    assert!(!has(&h, "inspector-drop-line"));
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
    std::thread::sleep(Duration::from_millis(250));
    h.draw();
    assert!(
        !esc_marker.exists(),
        "Escape during drag must not reach the terminal program"
    );

    // Control check: Esc without an active drag DOES reach the terminal program.
    key(&mut h, Key::Escape, Modifiers::default());
    wait_for(&mut h, "terminal receiving Esc", |_| esc_marker.exists());

    // 2. Focus on a question option and own-answer input: Esc cancels drag and
    // leaves focus inside the question panel.
    let mut ask = spawn_ask(&sock, session_id, &profile_id, scratch.path(), "Proceed?");
    wait_for(&mut h, "question option", |h| {
        has(h, "ask-option-0") && has(h, "ask-own")
    });
    for focus_target in ["ask-option-0", "ask-own"] {
        focus_node(&mut h, focus_target);
        assert_eq!(focused_id(&h), Some(focus_target));
        let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
        let ov_b = bounds(&h, "inspector-card-overview");
        pointer_event(&mut h, sx, sy, DragStep::Down);
        pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
        assert!(has(&h, "inspector-drop-line"));
        key(&mut h, Key::Escape, Modifiers::default());
        assert!(!has(&h, "inspector-drop-line"));
        assert_eq!(
            focused_id(&h),
            Some(focus_target),
            "Escape cancelling drag must keep focus in {focus_target}"
        );
        pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Up);
        assert_eq!(
            card_order(&h),
            vec!["questions", "overview", "processes", "messages"]
        );
    }
    let _ = ask.kill();
    let _ = ask.wait();
}

#[test]
fn tab_switch_by_key_before_first_move_ends_gesture() {
    let mut h = open_window(WIDE, &format!("{AGENT_REPORT}; exec cat"), None, None);
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section on tab 0", |h| {
        has(h, "inspector-section-processes")
    });
    press(&mut h, "inspector-section-overview");

    // Open a second identical agent tab with Cmd+T so both tabs share the exact
    // same 4-card layout (Overview folded).
    key(&mut h, Key::Character("t".into()), meta());
    wait_for(&mut h, "second agent tab", |h| {
        has(h, "session-1") && has(h, "inspector-section-processes")
    });
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
    // Switch back to tab 0.
    key(&mut h, Key::ArrowLeft, meta());
    wait_for(&mut h, "back on tab 0", |h| {
        has(h, "inspector-section-processes")
    });

    // Press down on tab 0's grip, switch to tab 1 with Cmd+Right BEFORE any move,
    // then move and release.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let ov_b = bounds(&h, "inspector-card-overview");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    key(&mut h, Key::ArrowRight, meta());
    wait_for(&mut h, "tab 1 shown", |h| {
        has(h, "inspector-section-processes")
    });

    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    assert!(
        !has(&h, "inspector-drop-line"),
        "old gesture must not start on the new tab"
    );
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );

    key(&mut h, Key::ArrowLeft, meta());
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
}

fn active_tab_id(h: &mut Harness, sock: &Path) -> String {
    let tabs = rpc(h, sock, "tab.list", json!({}));
    tabs["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["active"] == true)
        .and_then(|t| t["tab_id"].as_str())
        .expect("active tab_id")
        .to_owned()
}

#[test]
fn cmd_t_close_and_workspace_switch_before_first_move_end_gesture() {
    let sock = socket_path("shown-tab-changes");
    let scratch = Scratch::new("shown-tab-changes");
    let ws_dir = scratch.path().join("second-ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let mut h = open_window(
        WIDE,
        &format!("{AGENT_REPORT}; exec cat"),
        None,
        Some(sock.clone()),
    );
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section on tab 0", |h| {
        has(h, "inspector-section-processes")
    });
    press(&mut h, "inspector-section-overview");
    let tab0 = active_tab_id(&mut h, &sock);

    // 1. Cmd+T before first move: old gesture must not start on the new tab.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let ov_b = bounds(&h, "inspector-card-overview");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    key(&mut h, Key::Character("t".into()), meta());
    wait_for(&mut h, "new tab after Cmd+T", |h| {
        has(h, "session-1") && has(h, "inspector-section-processes")
    });
    let tab1 = active_tab_id(&mut h, &sock);
    assert_ne!(tab1, tab0, "Cmd+T must switch to a new tab");
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    assert!(
        !has(&h, "inspector-drop-line"),
        "Cmd+T before first move must end the old gesture"
    );
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );

    // 2. Cmd+W (close) before first move: old gesture must not start on tab 0.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    pointer_event(&mut h, sx, sy, DragStep::Down);
    key(&mut h, Key::Character("w".into()), meta());
    wait_for(&mut h, "back on tab 0 after Cmd+W", |h| {
        !has(h, "session-1") && has(h, "inspector-section-processes")
    });
    assert_eq!(active_tab_id(&mut h, &sock), tab0);
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    assert!(
        !has(&h, "inspector-drop-line"),
        "Cmd+W before first move must end the old gesture"
    );
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );

    // 3. External RPC switching workspace/tab before first move.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    pointer_event(&mut h, sx, sy, DragStep::Down);
    rpc(
        &mut h,
        &sock,
        "workspace.create",
        json!({ "name": "other", "folder": ws_dir }),
    );
    wait_for(&mut h, "new workspace tab", |h| {
        has(h, "inspector-section-processes")
    });
    let tab_other = active_tab_id(&mut h, &sock);
    assert_ne!(tab_other, tab0, "workspace.create must switch to new tab");
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Move);
    assert!(
        !has(&h, "inspector-drop-line"),
        "external workspace switch before first move must end the old gesture"
    );
    pointer_event(&mut h, sx, ov_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
}

fn is_card_lifted(h: &Harness, id: &str) -> bool {
    let dom = h.runtime().dom();
    let Some(node) = dom.by_id(id) else {
        return false;
    };
    let Ok(data) = dom.get(node) else {
        return false;
    };
    data.style().border_width >= 2.
}

fn wait_for_initial_save(h: &mut Harness, file: &Path) {
    let end = Instant::now() + LIMIT;
    while !file.exists() {
        assert!(Instant::now() < end, "initial workspaces.json missing");
        h.take_wake(Duration::from_millis(20));
        h.draw();
    }
    std::thread::sleep(Duration::from_millis(400));
    h.draw();
}

#[test]
fn round_3_cmd_t_mid_drag_hides_old_drag_and_first_new_drag_works() {
    let scratch = Scratch::new("r3-cmd-t");
    let file = scratch.path().join("workspaces.json");
    let mut h = open_window(
        WIDE,
        &format!("{AGENT_REPORT}; exec cat"),
        Some(file.clone()),
        None,
    );
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section on tab A", |h| {
        has(h, "inspector-section-processes")
    });
    press(&mut h, "inspector-section-overview");
    wait_for_initial_save(&mut h, &file);

    // Show the drop line and lifted card on tab A.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    assert!(is_card_lifted(&h, "inspector-card-messages"));

    // Cmd+T while still dragging: on B there is no line, no lifted card, and
    // releasing changes nothing and saves nothing.
    let release_counter = FileWriteCounter::start(&file);
    key(&mut h, Key::Character("t".into()), meta());
    wait_for(&mut h, "tab B shown", |h| {
        has(h, "session-1") && has(h, "inspector-section-processes")
    });
    assert!(!has(&h, "inspector-drop-line"), "line must be gone on B");
    assert!(
        !is_card_lifted(&h, "inspector-card-messages"),
        "lifted card must be gone on B"
    );
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    let release_writes = release_counter.finish();
    // Note: Cmd+T itself may save the new tab list, so verify the saved order
    // stayed default (never mutated by the release).
    if let Ok(bytes) = std::fs::read(&file) {
        if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
            let saved_ids: Vec<&str> = val["inspector_sections"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["id"].as_str())
                .collect();
            assert!(
                saved_ids.is_empty()
                    || saved_ids == vec!["overview", "processes", "questions", "messages"],
                "release on B must not save a reordered list: {saved_ids:?} (writes={release_writes})"
            );
        }
    }

    // The FIRST new drag on B must show the line, move Messages, and save once.
    let new_drag_counter = FileWriteCounter::start(&file);
    let (sx2, sy2) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b2 = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx2, sy2, DragStep::Down);
    pointer_event(&mut h, sx2, proc_b2.y + 4., DragStep::Move);
    assert!(
        has(&h, "inspector-drop-line"),
        "first new drag on B must show the drop line"
    );
    assert!(is_card_lifted(&h, "inspector-card-messages"));
    pointer_event(&mut h, sx2, proc_b2.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "messages", "processes", "questions"]
    );
    wait_saved_order(&file, &["overview", "messages", "processes", "questions"]);
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    assert_eq!(
        new_drag_counter.finish(),
        1,
        "first new drag on B must save exactly once"
    );
}

#[test]
fn round_3_cmd_w_and_workspace_switch_mid_drag_and_first_new_drag_works() {
    let scratch = Scratch::new("r3-w-ws");
    let file = scratch.path().join("workspaces.json");
    let sock = socket_path("r3-w-ws");
    let ws2_dir = scratch.path().join("ws2");
    std::fs::create_dir_all(&ws2_dir).unwrap();
    let mut h = open_window(
        WIDE,
        &format!("{AGENT_REPORT}; exec cat"),
        Some(file.clone()),
        Some(sock.clone()),
    );
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });
    press(&mut h, "inspector-section-overview");

    // 1. Cmd+W mid-drag: open tab 1, drag there, press Cmd+W -> release does
    // nothing on tab 0; first new drag on tab 0 works and saves once.
    key(&mut h, Key::Character("t".into()), meta());
    wait_for(&mut h, "tab 1", |h| {
        has(h, "session-1") && has(h, "inspector-section-processes")
    });
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    key(&mut h, Key::Character("w".into()), meta());
    wait_for(&mut h, "back on tab 0 after Cmd+W", |h| {
        !has(h, "session-1") && has(h, "inspector-section-processes")
    });
    assert!(!has(&h, "inspector-drop-line"));
    assert!(!is_card_lifted(&h, "inspector-card-messages"));
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
    wait_for_initial_save(&mut h, &file);

    // First new drag on tab 0 after Cmd+W.
    let counter1 = FileWriteCounter::start(&file);
    let (sx1, sy1) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b1 = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx1, sy1, DragStep::Down);
    pointer_event(&mut h, sx1, proc_b1.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    pointer_event(&mut h, sx1, proc_b1.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "messages", "processes", "questions"]
    );
    wait_saved_order(&file, &["overview", "messages", "processes", "questions"]);
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    assert_eq!(
        counter1.finish(),
        1,
        "first new drag after Cmd+W saves once"
    );

    // 2. Workspace switch mid-drag.
    rpc(
        &mut h,
        &sock,
        "workspace.create",
        json!({ "name": "other", "folder": ws2_dir }),
    );
    wait_for(&mut h, "second workspace", |h| {
        has(h, "inspector-section-processes")
    });
    let (sx2, sy2) = center(bounds(&h, "inspector-grip-messages"));
    let ov_b2 = bounds(&h, "inspector-card-overview");
    pointer_event(&mut h, sx2, sy2, DragStep::Down);
    pointer_event(&mut h, sx2, ov_b2.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    key(&mut h, Key::ArrowUp, meta());
    wait_for(&mut h, "first workspace", |h| {
        has(h, "inspector-section-processes")
    });
    assert!(!has(&h, "inspector-drop-line"));
    assert!(!is_card_lifted(&h, "inspector-card-messages"));
    pointer_event(&mut h, sx2, ov_b2.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "messages", "processes", "questions"]
    );

    // First new drag after workspace switch.
    let counter2 = FileWriteCounter::start(&file);
    let (sx3, sy3) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b3 = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx3, sy3, DragStep::Down);
    pointer_event(&mut h, sx3, proc_b3.y + proc_b3.height + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    pointer_event(&mut h, sx3, proc_b3.y + proc_b3.height + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "messages", "questions"]
    );
    wait_saved_order(&file, &["overview", "processes", "messages", "questions"]);
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    assert_eq!(
        counter2.finish(),
        1,
        "first new drag after workspace switch saves once"
    );
}

#[test]
fn esc_after_cmd_t_mid_drag_reaches_new_tab_program() {
    let scratch = Scratch::new("r3-esc-b");
    let sock = socket_path("r3-esc-b");
    let count_file = scratch.path().join("ready-count");
    let esc_dir = scratch.path().join("escs");
    std::fs::create_dir_all(&esc_dir).unwrap();
    let script = format!(
        "{AGENT_REPORT}; stty raw -echo; echo x >> '{}'; \
         /usr/bin/perl -e 'while (sysread(STDIN, my $b, 1)) {{ \
             if (ord($b) == 27) {{ open my $f, \">>\", $ARGV[0]; print $f \"ESC\\n\"; close $f; }} \
         }}' '{}/'$$",
        count_file.display(),
        esc_dir.display()
    );
    let mut h = open_window(WIDE, &script, None, Some(sock.clone()));
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "tab A ready", |h| {
        has(h, "inspector-section-processes")
            && std::fs::read_to_string(&count_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
                >= 1
    });
    press(&mut h, "inspector-section-overview");

    // Drag on tab A until drop line shows, then Cmd+T while still holding.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));

    key(&mut h, Key::Character("t".into()), meta());
    wait_for(&mut h, "tab B ready", |h| {
        has(h, "session-1")
            && has(h, "inspector-section-processes")
            && std::fs::read_to_string(&count_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
                >= 2
    });
    let tabs = rpc(&mut h, &sock, "tab.list", json!({}));
    let b_sid = tabs["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["active"] == true)
        .and_then(|t| t["session_id"].as_u64())
        .expect("active tab B session_id");
    focus_node(&mut h, &format!("terminal-input-{b_sid}"));
    key(&mut h, Key::Escape, Modifiers::default());
    wait_for(&mut h, "Esc received by tab B program", |_| {
        std::fs::read_dir(&esc_dir)
            .ok()
            .is_some_and(|mut it| it.next().is_some())
    });
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Up);
}

#[test]
fn round_3_cmd_t_and_back_to_a_while_held_ends_old_gesture() {
    let scratch = Scratch::new("r3-back-a");
    let file = scratch.path().join("workspaces.json");
    let mut h = open_window(
        WIDE,
        &format!("{AGENT_REPORT}; exec cat"),
        Some(file.clone()),
        None,
    );
    ensure_inspector_open(&mut h);
    wait_for(&mut h, "processes section on tab A", |h| {
        has(h, "inspector-section-processes")
    });
    press(&mut h, "inspector-section-overview");

    // Drag on tab A, Cmd+T, then Cmd+Left back to tab A while still held.
    let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx, sy, DragStep::Down);
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));

    key(&mut h, Key::Character("t".into()), meta());
    wait_for(&mut h, "tab B", |h| {
        has(h, "session-1") && has(h, "inspector-section-processes")
    });
    key(&mut h, Key::ArrowLeft, meta());
    wait_for(&mut h, "back on tab A", |h| {
        has(h, "inspector-section-processes")
    });

    // Move and release: must show no line and change/save nothing.
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
    assert!(!has(&h, "inspector-drop-line"));
    assert!(!is_card_lifted(&h, "inspector-card-messages"));
    pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "processes", "questions", "messages"]
    );
    wait_for_initial_save(&mut h, &file);

    // Next drag on tab A works on the first try and saves once.
    let counter = FileWriteCounter::start(&file);
    let (sx2, sy2) = center(bounds(&h, "inspector-grip-messages"));
    let proc_b2 = bounds(&h, "inspector-card-processes");
    pointer_event(&mut h, sx2, sy2, DragStep::Down);
    pointer_event(&mut h, sx2, proc_b2.y + 4., DragStep::Move);
    assert!(has(&h, "inspector-drop-line"));
    pointer_event(&mut h, sx2, proc_b2.y + 4., DragStep::Up);
    assert_eq!(
        card_order(&h),
        vec!["overview", "messages", "processes", "questions"]
    );
    wait_saved_order(&file, &["overview", "messages", "processes", "questions"]);
    std::thread::sleep(Duration::from_millis(500));
    h.draw();
    assert_eq!(counter.finish(), 1, "next drag on A must save once");
}

#[test]
#[ignore = "writes pictures to RUSTERM_TEST_PICTURES"]
fn inspector_order_pictures() {
    use std::sync::Arc;
    use surface_wgpu::Renderer;

    let dir =
        PathBuf::from(std::env::var_os("RUSTERM_TEST_PICTURES").expect("RUSTERM_TEST_PICTURES"));
    std::fs::create_dir_all(&dir).unwrap();
    let scratch = Scratch::new("pics");

    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(Renderer::request(&instance, None)).expect("a GPU");
    let mut renderer = pollster::block_on(Renderer::new(&adapter, wgpu::TextureFormat::Rgba8Unorm))
        .expect("a renderer");
    for font in rusterm::fonts() {
        renderer.text.add_shared_font(Arc::new(font));
    }
    for path in rusterm::system_fallback_font_paths() {
        let _ = renderer.text.add_font_file(path);
    }

    let save = |renderer: &mut Renderer, h: &mut Harness, size: (f32, f32), name: &str| {
        let runtime = h.runtime_mut();
        runtime.set_viewport(size.0, size.1).expect("viewport");
        let mut list = None;
        for _ in 0..8 {
            list = Some(
                runtime
                    .render_extended(size.0, size.1, &mut renderer.text)
                    .expect("frame"),
            );
            if !runtime.needs_frame() {
                break;
            }
        }
        let list = list.expect("list");
        let px = (size.0 as u32 * 2, size.1 as u32 * 2);
        let shot = renderer
            .capture_extended(&list, px.0, px.1, 2.)
            .expect("capture");
        let mut file = b"BM".to_vec();
        let length = 54 + shot.rgba.len() as u32;
        for word in [length, 0, 54, 40, shot.width, shot.height] {
            file.extend(word.to_le_bytes());
        }
        file.extend([1, 0, 32, 0]);
        file.extend([0; 24]);
        for row in shot.rgba.chunks(shot.width as usize * 4).rev() {
            for pixel in row.chunks(4) {
                file.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
            }
        }
        std::fs::write(dir.join(name), file).unwrap();
    };

    for (label, size) in [("wide", WIDE), ("narrow", NARROW)] {
        let sock = socket_path(label);
        let mut h = open_window(
            size,
            &format!("{AGENT_REPORT}; exec cat"),
            None,
            Some(sock.clone()),
        );
        ensure_inspector_open(&mut h);
        wait_for(&mut h, "processes section", |h| {
            has(h, "inspector-section-processes")
        });
        press(&mut h, "inspector-section-overview");

        save(
            &mut renderer,
            &mut h,
            size,
            &format!("539-order-rest-{label}.bmp"),
        );

        // During a drag (Messages lifted, blue line between Overview and Processes).
        let (sx, sy) = center(bounds(&h, "inspector-grip-messages"));
        let proc_b = bounds(&h, "inspector-card-processes");
        pointer_event(&mut h, sx, sy, DragStep::Down);
        pointer_event(&mut h, sx, proc_b.y + 4., DragStep::Move);
        save(
            &mut renderer,
            &mut h,
            size,
            &format!("539-order-drag-{label}.bmp"),
        );
        key(&mut h, Key::Escape, Modifiers::default());

        // With a waiting question at the top (no grip on Questions).
        let (session_id, profile_id) = first_caller(&mut h, &sock);
        let mut ask = spawn_ask(
            &sock,
            session_id,
            &profile_id,
            scratch.path(),
            "Delete the 14 old test records?",
        );
        wait_for(&mut h, "pinned question", |h| {
            has(h, "inspector-section-questions-badge")
        });
        save(
            &mut renderer,
            &mut h,
            size,
            &format!("539-order-question-{label}.bmp"),
        );
        let _ = ask.kill();
        let _ = ask.wait();
        drop(h);
    }
}
