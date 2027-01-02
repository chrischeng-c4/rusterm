//! Window tests for foldable Tab Inspector sections (#539 PR 1).
//!
//! Uses isolated temporary folders, sockets, and `/bin/sh` only.

#[path = "support/home.rs"]
mod home;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::cli::send_request;
use rusterm::daemon::DaemonServer;
use rusterm::notify::NoopNotifier;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface::{Rect, Role};
use surface_app::{Key, KeyPress, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const LIMIT: Duration = Duration::from_secs(20);
const WIDE: (f32, f32) = (1280., 800.);
const AGENT_REPORT: &str = "printf '\\033]7501;state=working:app=claude-code\\033\\\\'";

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rusterm-isec-{label}-{}-{n}", std::process::id()));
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
        "/tmp/rt-isec-{label}-{}-{n}.sock",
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

fn sh(script: &str) -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", "/tmp")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
        .env("PS1", "$ ");
    options.alone();
    options
}

fn open_window(size: (f32, f32), script: &str, file: Option<PathBuf>) -> Harness {
    let script = script.to_owned();
    let mut harness = Harness::open(size.0, size.1, move |wake| {
        let script = script.clone();
        let launch = move || {
            Ok(Launch {
                options: sh(&script),
                fallback: false,
            })
        };
        let clipboard = Clipboard::memory();
        let wake = move || wake.wake();
        match file.clone() {
            Some(file) => rusterm::live_app_at(wake, launch, clipboard, file),
            None => rusterm::live_app(wake, launch, clipboard),
        }
    });
    harness.draw();
    harness
}

fn has(h: &Harness, id: &str) -> bool {
    h.runtime().dom().by_id(id).is_some()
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
    let deadline = Instant::now() + LIMIT;
    while !done(h) {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(h.take_wake(left), "timed out waiting for {what}");
        h.draw();
    }
}

fn wait_file(file: &Path, what: &str, done: impl Fn(&Value) -> bool) {
    let deadline = Instant::now() + LIMIT;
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

fn expanded_of(h: &Harness, id: &str) -> Option<bool> {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    dom.get(node).unwrap().expanded_state()
}

fn role_of(h: &Harness, id: &str) -> Role {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    dom.get(node).unwrap().role()
}

fn bounds_of(h: &Harness, id: &str) -> Rect {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    h.runtime().computed().expect("layout").nodes[node.index()].bounds
}

fn y_of(h: &Harness, id: &str) -> f32 {
    bounds_of(h, id).y
}

fn texts_of(h: &Harness, id: &str) -> String {
    let dom = h.runtime().dom();
    let root = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(next) = stack.pop() {
        let data = dom.get(next).unwrap();
        if let Some(t) = data.text_value() {
            out.push(t.to_owned());
        }
        let children: Vec<_> = dom.children(next).collect();
        stack.extend(children.into_iter().rev());
    }
    out.join(" ")
}

fn focus_id(h: &mut Harness, id: &str) {
    h.runtime_mut().queue().focus(id);
    h.runtime_mut().flush().expect("flush focus");
    h.draw();
}

fn term_input_id(h: &Harness) -> String {
    let dom = h.runtime().dom();
    dom.iter()
        .find_map(|(_, node)| {
            let id = node.stable_id()?;
            id.starts_with("terminal-input-").then(|| id.to_owned())
        })
        .expect("terminal-input node")
}

struct AskWindow {
    harness: Harness,
    socket: PathBuf,
}

impl AskWindow {
    fn open(size: (f32, f32)) -> Self {
        let socket = socket_path("window");
        let for_app = socket.clone();
        let clipboard = Clipboard::memory();
        let harness = Harness::open(size.0, size.1, move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    Ok(Launch {
                        options: sh("read a"),
                        fallback: false,
                    })
                },
                clipboard.clone(),
                None,
                for_app.clone(),
            )
        });
        Self { harness, socket }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let socket = self.socket.clone();
        let name = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(send_request(&socket, &name, params)));
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(result) = rx.try_recv() {
                return result.unwrap_or_else(|why| panic!("{method}: {why}"));
            }
            assert!(Instant::now() < deadline, "no answer to {method}");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn shows(&mut self, id: &str) {
        wait_for(&mut self.harness, id, |h| has(h, id));
    }

    fn gone(&mut self, id: &str) {
        wait_for(&mut self.harness, &format!("gone {id}"), |h| !has(h, id));
    }

    fn first_caller(&mut self) -> (u64, String) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let tabs = self.rpc("tab.list", json!({}));
            let tab = &tabs["tabs"][0];
            if let (Some(session), Some(profile)) =
                (tab["session_id"].as_u64(), tab["profile_id"].as_str())
            {
                return (session, profile.to_owned());
            }
            assert!(Instant::now() < deadline, "no first tab");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    fn term_size(&mut self) -> (u32, u32) {
        let deadline = Instant::now() + LIMIT;
        loop {
            self.harness.draw();
            let dom = self.harness.runtime().dom();
            if let Some(bar) = dom.by_id("status-bar") {
                let mut stack = vec![bar];
                while let Some(cur) = stack.pop() {
                    let d = dom.get(cur).unwrap();
                    for text in [d.text_value().unwrap_or_default(), d.name()] {
                        if let Some((c, r)) = text.trim().split_once(" × ") {
                            if let (Ok(cols), Ok(rows)) = (c.parse::<u32>(), r.parse::<u32>()) {
                                return (cols, rows);
                            }
                        }
                    }
                    stack.extend(dom.children(cur));
                }
            }
            assert!(Instant::now() < deadline, "no terminal size in status bar");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn ask(&self, session: u64, profile: &str, title: &str, text: &str, options: &[&str]) -> Child {
        let body = json!({
            "questions": [{
                "name": title,
                "question": text,
                "options": options.iter().map(|l| json!({
                    "label": l,
                    "description": format!("Description for {l}"),
                })).collect::<Vec<_>>(),
            }],
        });
        let mut cmd = Command::new(BIN);
        cmd.alone();
        cmd.env("RUSTERM_SOCKET", &self.socket)
            .env("RUSTERM_SESSION_ID", session.to_string())
            .env("RUSTERM_PROFILE_ID", profile)
            .arg("ask")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("rusterm ask starts");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.to_string().as_bytes())
            .unwrap();
        child
    }

    fn answer_of(&mut self, mut child: Child) -> Value {
        let deadline = Instant::now() + LIMIT;
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "ask child did not finish");
            self.harness.settle(Duration::from_millis(20), LIMIT);
        }
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        serde_json::from_str(out.trim()).expect("ask json output")
    }
}

impl Drop for AskWindow {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

#[test]
fn sections_replace_page_bar_and_fold_with_mouse_and_keyboard() {
    let script = format!("stty -echo; {AGENT_REPORT}; read a");
    let mut h = open_window(WIDE, &script, None);
    press(&mut h, "inspector-toggle-btn");
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });

    // Old page bar ids must be gone.
    for old in [
        "inspector-tab-overview",
        "inspector-tab-processes",
        "inspector-tab-questions",
    ] {
        assert!(!has(&h, old), "old page bar id {old} must not exist");
    }

    // Default state: Overview unfolded, Processes, Questions and Messages folded.
    assert_eq!(role_of(&h, "inspector-section-overview"), Role::Button);
    assert_eq!(role_of(&h, "inspector-section-processes"), Role::Button);
    assert_eq!(role_of(&h, "inspector-section-questions"), Role::Button);
    assert_eq!(role_of(&h, "inspector-section-messages"), Role::Button);
    assert_eq!(expanded_of(&h, "inspector-section-overview"), Some(true));
    assert_eq!(expanded_of(&h, "inspector-section-processes"), Some(false));
    assert_eq!(expanded_of(&h, "inspector-section-questions"), Some(false));
    assert_eq!(expanded_of(&h, "inspector-section-messages"), Some(false));
    assert!(!has(&h, "inspector-processes"));
    assert!(!has(&h, "inspector-questions"));
    assert!(!has(&h, "inspector-messages"));

    // Order top to bottom: Overview < Processes < Questions < Messages.
    let oy = y_of(&h, "inspector-section-overview");
    let py = y_of(&h, "inspector-section-processes");
    let qy = y_of(&h, "inspector-section-questions");
    let my = y_of(&h, "inspector-section-messages");
    assert!(
        oy < py && py < qy && qy < my,
        "expected {oy} < {py} < {qy} < {my}"
    );

    // Fold and unfold with mouse press.
    press(&mut h, "inspector-section-processes");
    assert_eq!(expanded_of(&h, "inspector-section-processes"), Some(true));
    assert!(has(&h, "inspector-processes"));
    assert!(has(&h, "info-auto-nudge"), "Overview stays unfolded too");

    // Keyboard: focus Processes header, Space folds it, Enter unfolds it.
    focus_id(&mut h, "inspector-section-processes");
    key(&mut h, Key::Space, Modifiers::default());
    assert_eq!(expanded_of(&h, "inspector-section-processes"), Some(false));
    assert!(!has(&h, "inspector-processes"));
    key(&mut h, Key::Enter, Modifiers::default());
    assert_eq!(expanded_of(&h, "inspector-section-processes"), Some(true));
    assert!(has(&h, "inspector-processes"));
}

#[test]
fn section_folding_is_shared_across_tabs_and_saved_on_cold_restart() {
    let scratch = Scratch::new("saved-sections");
    let root = scratch.path();
    let file = root.join("workspaces.json");
    let initial = json!({
        "version": 2,
        "profile": { "id": "default", "name": "Default" },
        "selected": 0,
        "inspector_open": true,
        "workspaces": [{
            "name": "home",
            "folder": null,
            "selected": 0,
            "tabs": [{ "folder": root }, { "folder": root }],
        }],
    });
    std::fs::write(&file, serde_json::to_vec(&initial).unwrap()).unwrap();

    let script = format!("stty -echo; {AGENT_REPORT}; read a");
    let mut h = open_window(WIDE, &script, Some(file.clone()));
    wait_for(&mut h, "overview section", |h| {
        has(h, "inspector-section-overview")
    });
    wait_for(&mut h, "processes section", |h| {
        has(h, "inspector-section-processes")
    });

    // Fold Overview, unfold Processes on tab 0.
    press(&mut h, "inspector-section-overview");
    press(&mut h, "inspector-section-processes");
    assert_eq!(expanded_of(&h, "inspector-section-overview"), Some(false));
    assert_eq!(expanded_of(&h, "inspector-section-processes"), Some(true));

    // Switch to tab 1: same folding state.
    press(&mut h, "session-1");
    wait_for(&mut h, "processes section on tab 1", |h| {
        has(h, "inspector-section-processes")
    });
    assert_eq!(expanded_of(&h, "inspector-section-overview"), Some(false));
    assert_eq!(expanded_of(&h, "inspector-section-processes"), Some(true));

    wait_file(&file, "saved inspector_sections", |v| {
        let Some(arr) = v["inspector_sections"].as_array() else {
            return false;
        };
        arr.iter()
            .any(|e| e["id"] == "overview" && e["open"] == false)
            && arr
                .iter()
                .any(|e| e["id"] == "processes" && e["open"] == true)
    });
    drop(h);

    // Cold restart restores the exact folding state.
    let mut h2 = open_window(WIDE, &script, Some(file));
    wait_for(&mut h2, "restored sections", |h| {
        has(h, "inspector-section-processes")
    });
    assert_eq!(expanded_of(&h2, "inspector-section-overview"), Some(false));
    assert_eq!(expanded_of(&h2, "inspector-section-processes"), Some(true));
}

#[test]
fn section_folding_is_restored_on_daemon_reattach_path() {
    let scratch = Scratch::new("reattach-sections");
    let root = std::fs::canonicalize(scratch.path()).unwrap();
    let file = root.join("workspaces.json");
    let sock = socket_path("daemon");
    let control = socket_path("dcontrol");
    let initial = json!({
        "version": 2,
        "profile": { "id": "default", "name": "Default" },
        "selected": 0,
        "inspector_open": true,
        "inspector_sections": [
            { "id": "overview", "open": false },
            { "id": "processes", "open": true },
            { "id": "questions", "open": false },
        ],
        "workspaces": [{
            "name": "home",
            "folder": null,
            "selected": 0,
            "tabs": [{ "folder": root }],
        }],
    });
    std::fs::write(&file, serde_json::to_vec(&initial).unwrap()).unwrap();

    let server = DaemonServer::start(&sock).expect("start daemon");
    let script = format!("stty -echo; {AGENT_REPORT}; read a");

    // GUI 1 restores, detaches keeping daemon alive.
    {
        let (sock1, file1, control1, script1) =
            (sock.clone(), file.clone(), control.clone(), script.clone());
        let mut h1 = Harness::open(WIDE.0, WIDE.1, move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: sh(&script1),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(file1.clone()),
                Arc::new(NoopNotifier),
                sock1.clone(),
                Some(control1.clone()),
            )
        });
        wait_for(&mut h1, "processes section in gui 1", |h| {
            has(h, "inspector-section-processes")
        });
        assert!(!h1.runtime_mut().request_close().expect("close 1"));
        h1.draw();
        h1.runtime_mut()
            .activate("quit-detach")
            .expect("detach button");
        h1.draw();
        assert!(h1.runtime_mut().take_close());
    }
    std::thread::sleep(Duration::from_millis(120));

    // GUI 2 reattaches to the running daemon with the same saved file.
    let (sock2, file2, control2) = (sock.clone(), file.clone(), control.clone());
    let mut h2 = Harness::open(WIDE.0, WIDE.1, move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            move || {
                Ok(Launch {
                    options: sh("read a"),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            Some(file2.clone()),
            Arc::new(NoopNotifier),
            sock2.clone(),
            Some(control2.clone()),
        )
    });
    wait_for(&mut h2, "processes section after reattach", |h| {
        has(h, "inspector-section-processes")
    });
    assert_eq!(expanded_of(&h2, "inspector-section-overview"), Some(false));
    assert_eq!(expanded_of(&h2, "inspector-section-processes"), Some(true));
    assert_eq!(expanded_of(&h2, "inspector-section-questions"), Some(false));
    assert_eq!(expanded_of(&h2, "inspector-section-messages"), Some(false));

    assert!(!h2.runtime_mut().request_close().expect("close 2"));
    h2.draw();
    h2.runtime_mut()
        .activate("quit-stop-all")
        .expect("stop-all button");
    h2.draw();
    if has(&h2, "stop-confirm") {
        press(&mut h2, "stop-confirm");
    }
    let deadline = Instant::now() + LIMIT;
    loop {
        h2.draw();
        if has(&h2, "stop-confirm") {
            press(&mut h2, "stop-confirm");
        }
        if h2.runtime_mut().take_close() {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let dom = h2.runtime().dom();
            let texts: Vec<_> = dom.iter().filter_map(|(_, n)| n.text_value()).collect();
            panic!("did not close: {texts:?}");
        }
        let _ = h2.take_wake(left.min(Duration::from_millis(50)));
    }
    drop(h2);
    server.join();
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(&control);
}

#[test]
fn waiting_question_pins_without_taking_focus_or_resizing_and_cmd_j_unfolds_and_focuses() {
    let mut w = AskWindow::open(WIDE);
    let (session, profile) = w.first_caller();
    press(&mut w.harness, "inspector-toggle-btn");
    w.shows("inspector-pane");
    w.shows("inspector-section-overview");

    let term = term_input_id(&w.harness);
    focus_id(&mut w.harness, &term);
    let size_before = w.term_size();

    let q1 = w.ask(session, &profile, "First", "Ship this?", &["Yes", "No"]);
    w.shows("ask-panel");
    assert_eq!(
        w.harness.runtime().focused(),
        Some(term.as_str()),
        "question arrival must not steal focus"
    );
    assert_eq!(
        w.term_size(),
        size_before,
        "pinning must not resize terminal"
    );
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-questions"),
        Some(true)
    );
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-overview"),
        Some(false)
    );
    assert!(
        y_of(&w.harness, "inspector-section-questions")
            < y_of(&w.harness, "inspector-section-overview"),
        "pinned Questions must appear above Overview"
    );
    assert!(texts_of(&w.harness, "inspector-section-questions").contains("1 waits"));

    // User folds pinned Questions while focus is inside -> focus goes to header,
    // waiting dot appears on toggle button, terminal size stays unchanged.
    focus_id(&mut w.harness, "ask-option-0");
    press(&mut w.harness, "inspector-section-questions");
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-questions"),
        Some(false)
    );
    assert_eq!(
        w.harness.runtime().focused(),
        Some("inspector-section-questions")
    );
    assert!(has(&w.harness, "inspector-waiting-dot"));
    assert_eq!(
        w.term_size(),
        size_before,
        "folding must not resize terminal"
    );

    // ⌘J unfolds Questions, clears waiting dot, and moves focus into the question.
    key(&mut w.harness, Key::Character("j".into()), meta());
    w.shows("ask-panel");
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-questions"),
        Some(true)
    );
    assert!(!has(&w.harness, "inspector-waiting-dot"));
    assert!(
        w.harness
            .runtime()
            .focused()
            .is_some_and(|id| id.starts_with("ask-")),
        "got {:?}",
        w.harness.runtime().focused()
    );

    // Answer the question: terminal size stays unchanged and Overview returns unfolded.
    press(&mut w.harness, "ask-option-0");
    press(&mut w.harness, "ask-send");
    let ans = w.answer_of(q1);
    assert_eq!(ans["answers"][0]["chosen"], json!(["Yes"]));
    w.gone("ask-panel");
    assert_eq!(
        w.term_size(),
        size_before,
        "end of question must not resize terminal"
    );
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-overview"),
        Some(true)
    );
}

#[test]
fn pinned_question_stays_reachable_at_500x700_and_320x640() {
    for size in [(500., 700.), (320., 640.)] {
        let mut w = AskWindow::open(size);
        let (session, profile) = w.first_caller();
        let size_before = w.term_size();
        let q1 = w.ask(
            session,
            &profile,
            "Size",
            "Pick one option",
            &["Alpha", "Beta"],
        );
        w.shows("inspector-waiting-dot");
        press(&mut w.harness, "inspector-toggle-btn");
        w.shows("ask-panel");
        w.shows("ask-send");
        w.shows("inspector-section-overview");

        let pane = bounds_of(&w.harness, "inspector-pane");
        let send = bounds_of(&w.harness, "ask-send");
        let overview = bounds_of(&w.harness, "inspector-section-overview");
        assert!(
            send.y + send.height <= pane.y + pane.height + 0.5,
            "{size:?}: ask-send {send:?} clipped by pane {pane:?}"
        );
        assert!(
            overview.y + overview.height <= pane.y + pane.height + 0.5,
            "{size:?}: overview header {overview:?} clipped by pane {pane:?}"
        );
        assert_eq!(w.term_size(), size_before);
        press(&mut w.harness, "ask-option-0");
        press(&mut w.harness, "ask-send");
        let _ = w.answer_of(q1);
    }
}
