//! Headless end-to-end RED tests for agent questions inside the Tab Inspector (#501).
//!
//! Aligns with `docs/inspector-questions.md`, Folio `Rusterm Design`
//! `design-rusterm-ask-inspector-501` `v1` (approved HTML `6d3cdc48`), and `#499` routing.
//! Uses synthetic data and isolated temporary sockets/homes only.

#[path = "support/home.rs"]
mod home;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::cli::send_request;
use rusterm::notify::NoopNotifier;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface_app::{Event, Key, KeyPress, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const LIMIT: Duration = Duration::from_secs(20);
const WIDE: (f32, f32) = (1280., 800.);
const NARROW: (f32, f32) = (900., 800.);

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn socket_path(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(format!(
        "/tmp/rt-iqf-{label}-{}-{n}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

#[derive(Clone)]
struct Caller {
    socket: PathBuf,
    session: u64,
    profile: String,
    tab_id: String,
}

struct Window {
    harness: Harness,
    socket: PathBuf,
}

impl Window {
    fn open(size: (f32, f32)) -> Self {
        let daemon = socket_path("no-daemon");
        let socket = socket_path("window");
        let for_app = socket.clone();
        let clipboard = Clipboard::memory();
        let notifier: Arc<dyn rusterm::notify::Notifier> = Arc::new(NoopNotifier);
        let harness = Harness::open(size.0, size.1, move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                || {
                    let mut options = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    options.alone();
                    Ok(Launch {
                        options,
                        fallback: false,
                    })
                },
                clipboard.clone(),
                None,
                Arc::clone(&notifier),
                daemon.clone(),
                Some(for_app.clone()),
            )
        });
        Self { harness, socket }
    }

    fn resize(&mut self, width: f32, height: f32) {
        self.harness.resize(width, height);
        self.harness.draw();
        self.harness.draw();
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

    fn first_caller(&mut self) -> Caller {
        let deadline = Instant::now() + LIMIT;
        loop {
            let tabs = self.rpc("tab.list", json!({}));
            let tab = &tabs["tabs"][0];
            if let (Some(session), Some(tab_id), Some(profile)) = (
                tab["session_id"].as_u64(),
                tab["tab_id"].as_str(),
                tab["profile_id"].as_str(),
            ) {
                return Caller {
                    socket: self.socket.clone(),
                    session,
                    profile: profile.to_owned(),
                    tab_id: tab_id.to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "first shell did not start");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    fn open_tab(&mut self, session_name: Option<&str>, focus: bool) -> Caller {
        let mut params = json!({ "focus": focus });
        if let Some(name) = session_name {
            params["session_name"] = json!(name);
        }
        let opened = self.rpc("tab.open", params);
        let session = opened["session_id"].as_u64().expect("session_id");
        let deadline = Instant::now() + LIMIT;
        loop {
            let status = self.rpc("tab.status", json!({ "session_id": session }));
            if let (Some(tab_id), Some(profile)) =
                (status["tab_id"].as_str(), status["profile_id"].as_str())
            {
                return Caller {
                    socket: self.socket.clone(),
                    session,
                    profile: profile.to_owned(),
                    tab_id: tab_id.to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "tab {session} not ready");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    fn focus_tab(&mut self, caller: &Caller) {
        self.rpc("tab.focus", json!({ "session_id": caller.session }));
        self.harness.draw();
    }

    fn open_tab_menu(&mut self, index: usize) {
        self.harness.draw();
        let id = format!("session-{index}");
        let node = self
            .harness
            .runtime()
            .dom()
            .by_id(&id)
            .unwrap_or_else(|| panic!("no tab node {id}"));
        let bounds = self.harness.runtime().computed().expect("layout").nodes[node.index()].bounds;
        self.harness
            .runtime_mut()
            .dispatch(Event::SecondaryDown {
                x: bounds.x + bounds.width * 0.5,
                y: bounds.y + bounds.height * 0.5,
            })
            .expect("right click tab");
        self.harness.draw();
        self.harness.draw();
    }

    fn screen(&mut self, caller: &Caller) -> String {
        self.rpc(
            "tab.read",
            json!({ "session_id": caller.session, "lines": 200 }),
        )["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn has(&self, id: &str) -> bool {
        self.harness.runtime().dom().by_id(id).is_some()
    }

    fn count_id(&self, id: &str) -> usize {
        self.harness
            .runtime()
            .dom()
            .iter()
            .filter(|(_, n)| n.stable_id() == Some(id))
            .count()
    }

    fn inside(&self, root: &str, id: &str) -> bool {
        let dom = self.harness.runtime().dom();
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

    fn node_text(&self, id: &str) -> String {
        let dom = self.harness.runtime().dom();
        let node = dom
            .by_id(id)
            .unwrap_or_else(|| panic!("no node {id} is shown"));
        let data = dom.get(node).expect("node data");
        if let Some(val) = data.text_value() {
            return val.to_owned();
        }
        let mut out = String::new();
        let mut stack = vec![node];
        while let Some(cur) = stack.pop() {
            let d = dom.get(cur).expect("descendant");
            if let Some(val) = d.text_value() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(val);
            }
            let children: Vec<_> = dom.children(cur).collect();
            stack.extend(children.into_iter().rev());
        }
        if out.is_empty() {
            data.name().to_owned()
        } else {
            out
        }
    }

    fn bounds(&self, id: &str) -> surface::Rect {
        let dom = self.harness.runtime().dom();
        let layout = self.harness.runtime().computed().expect("layout");
        let node = dom
            .by_id(id)
            .unwrap_or_else(|| panic!("no node {id} is shown"));
        layout.nodes[node.index()].bounds
    }

    fn focus_id(&mut self, id: &str) {
        self.shows(id);
        let runtime = self.harness.runtime_mut();
        runtime.queue().focus(id);
        runtime.flush().expect("flush focus");
        self.harness.draw();
        assert_eq!(
            self.focused().as_deref(),
            Some(id),
            "expected focus on {id}"
        );
    }

    fn terminal_input_id(&self, caller: &Caller) -> String {
        let expected = format!("terminal-input-{}", caller.session);
        if self.has(&expected) {
            return expected;
        }
        let matches: Vec<String> = self
            .harness
            .runtime()
            .dom()
            .iter()
            .filter_map(|(_, n)| {
                n.stable_id()
                    .filter(|id| id.starts_with("terminal-input-"))
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected exactly one active terminal input, got {matches:?}"
        );
        matches[0].clone()
    }

    fn texts(&self) -> String {
        let nodes = self.harness.runtime().snapshot().dom.nodes;
        let mut all = String::new();
        for node in &nodes {
            all.push_str(node.name());
            all.push('\n');
            all.push_str(node.text_value().unwrap_or_default());
            all.push('\n');
        }
        all
    }

    /// Reads the `cols × rows` readout strictly inside `status-bar` and waits
    /// for two consecutive draws to report the same stable size.
    fn term_size(&mut self) -> (u32, u32) {
        let deadline = Instant::now() + LIMIT;
        let mut prev: Option<(u32, u32)> = None;
        loop {
            self.harness.draw();
            let mut found = None;
            let dom = self.harness.runtime().dom();
            if let Some(bar) = dom.by_id("status-bar") {
                let mut stack = vec![bar];
                while let Some(cur) = stack.pop() {
                    let d = dom.get(cur).expect("status-bar descendant");
                    for text in [d.text_value().unwrap_or_default(), d.name()] {
                        if let Some((c, r)) = text.trim().split_once(" × ") {
                            if let (Ok(cols), Ok(rows)) =
                                (c.trim().parse::<u32>(), r.trim().parse::<u32>())
                            {
                                found = Some((cols, rows));
                                break;
                            }
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                    stack.extend(dom.children(cur));
                }
            }
            if let Some(sz) = found {
                if prev == Some(sz) {
                    return sz;
                }
                prev = Some(sz);
            }
            assert!(Instant::now() < deadline, "no stable terminal size readout");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + LIMIT;
        loop {
            self.harness.draw();
            if done(self) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}:\n{}", self.texts());
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn shows(&mut self, id: &str) {
        self.until(id, |w| w.has(id));
    }

    fn gone(&mut self, id: &str) {
        self.until(&format!("{id} gone"), |w| !w.has(id));
    }

    fn press(&mut self, id: &str) {
        self.shows(id);
        let deadline = Instant::now() + LIMIT;
        while let Err(why) = self.harness.runtime_mut().activate(id) {
            assert!(Instant::now() < deadline, "{id}: {why:?}");
            self.harness.take_wake(Duration::from_millis(20));
            self.harness.draw();
        }
        self.harness.draw();
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        let press = KeyPress::new(key, modifiers);
        let runtime = self.harness.runtime_mut();
        if modifiers.meta {
            assert!(runtime.shortcut(&press).expect("shortcut"));
        } else {
            runtime.key(&press).expect("key");
        }
        self.harness.settle(Duration::from_millis(50), LIMIT);
        self.harness.draw();
    }

    fn key_repeat(&mut self, key: Key, modifiers: Modifiers) {
        let mut press = KeyPress::new(key, modifiers);
        press.repeat = true;
        self.harness.runtime_mut().key(&press).expect("repeat key");
        self.harness.settle(Duration::from_millis(50), LIMIT);
        self.harness.draw();
    }

    fn focused(&self) -> Option<String> {
        self.harness.runtime().focused().map(str::to_owned)
    }

    fn write_own(&mut self, text: &str) {
        self.press("ask-own");
        self.harness
            .runtime_mut()
            .dispatch(Event::Text(text.into()))
            .expect("text");
        self.harness.draw();
    }

    fn end_of(&mut self, mut child: Child) -> (i32, String, String) {
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = child.try_wait().expect("child") {
                break status;
            }
            assert!(Instant::now() < deadline, "command did not finish");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        };
        let mut out = String::new();
        let mut err = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (status.code().unwrap_or(-1), out, err)
    }

    fn answer_of(&mut self, child: Child) -> Value {
        let (code, out, err) = self.end_of(child);
        assert_eq!(code, 0, "{err}");
        serde_json::from_str(&out).unwrap_or_else(|why| panic!("{why}: {out}"))
    }
}

impl Caller {
    fn ask(&self, args: &[&str], question: &Value) -> Child {
        let mut cmd = Command::new(BIN);
        cmd.alone();
        cmd.env("RUSTERM_SOCKET", &self.socket)
            .env("RUSTERM_SESSION_ID", self.session.to_string())
            .env("RUSTERM_PROFILE_ID", &self.profile)
            .arg("ask")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("rusterm ask starts");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(question.to_string().as_bytes())
            .expect("write question");
        child
    }
}

fn question(name: &str, text: &str, multiple: bool, labels: &[&str]) -> Value {
    json!({
        "name": name,
        "question": text,
        "multiple": multiple,
        "options": labels
            .iter()
            .map(|l| json!({"label": l, "description": format!("About {l}.")}))
            .collect::<Vec<_>>(),
    })
}

fn call(qs: &[Value]) -> Value {
    json!({ "questions": qs })
}

fn meta() -> Modifiers {
    Modifiers {
        meta: true,
        ..Modifiers::default()
    }
}

fn let_pass(window: &mut Window, span: Duration) {
    let end = Instant::now() + span;
    while Instant::now() < end {
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }
}

fn designate_console(window: &mut Window, tab_index: usize) {
    window.open_tab_menu(tab_index);
    window.shows("tab-menu-console");
    window.press("tab-menu-console");
}

#[test]
fn question_and_origin_card_render_inside_inspector_without_bottom_panel_or_pty_resize() {
    let mut window = Window::open(WIDE);
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    designate_console(&mut window, 0);

    // Open Inspector first on the wide window and record baseline terminal size.
    window.press("inspector-toggle-btn");
    window.shows("inspector-pane");
    let before = window.term_size();
    let worker_screen_before = window.screen(&worker);
    let console_screen_before = window.screen(&console);

    let asked = worker.ask(
        &[],
        &call(&[question(
            "Auth",
            "Pick sign-in?",
            false,
            &["Passkey", "Email"],
        )]),
    );

    // #539 Rule 5/12: Inspector is already open, so Questions pins unfolded
    // without resizing PTY and without the toggle-button waiting dot.
    window.shows("inspector-questions");
    assert!(!window.has("inspector-waiting-dot"));
    assert_eq!(window.term_size(), before, "arrival must not resize PTY");

    // Explicit ⌘J focuses the pinned Questions panel inside Inspector.
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-questions");
    assert!(
        window.inside("inspector-pane", "ask-panel"),
        "ask-panel must render inside inspector-pane"
    );
    assert_eq!(
        window.count_id("ask-panel"),
        1,
        "must not render a second ask-panel below terminal"
    );
    assert_eq!(window.term_size(), before, "answering must not resize PTY");
    assert!(
        !window.has("ask-forward"),
        "console must not show re-forward"
    );

    // Origin tab shows read-only waiting card inside its Inspector with zero answering controls.
    // Click Questions explicitly on the worker tab (⌘J jumps to the console tab).
    window.focus_tab(&worker);
    if !window.has("inspector-pane") {
        window.press("inspector-toggle-btn");
    }
    window.shows("inspector-pane");
    if !window.has("inspector-questions") {
        window.press("inspector-section-questions");
    }
    window.shows("ask-forwarded");
    assert!(
        window.inside("inspector-pane", "ask-forwarded"),
        "origin waiting card must live inside inspector-pane"
    );
    assert_eq!(window.count_id("ask-forwarded"), 1);
    assert!(!window.has("ask-option-0"));
    assert!(!window.has("ask-own"));
    window.press("ask-go-console");

    // Answer in console -> original caller receives exact #499 JSON once.
    window.shows("ask-option-1");
    assert!(window.inside("inspector-pane", "ask-panel"));
    assert_eq!(window.count_id("ask-panel"), 1);
    window.press("ask-option-1");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "answered", "answers": [{"name": "Auth", "chosen": ["Email"], "own": null}]})
    );
    assert_eq!(
        window.term_size(),
        before,
        "after answer PTY stays same size"
    );
    assert_eq!(window.screen(&worker), worker_screen_before);
    assert_eq!(window.screen(&console), console_screen_before);
    assert!(!window.texts().contains(&console.tab_id));
}

#[test]
fn non_intrusive_arrival_collapsed_or_other_page_keeps_focus_and_ignores_hidden_keys() {
    let mut window = Window::open(WIDE);
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    designate_console(&mut window, 0);

    // Keep Inspector collapsed and focus the console's terminal input via queue().focus/flush().
    assert!(!window.has("inspector-pane"));
    let term_id = window.terminal_input_id(&console);
    window.focus_id(&term_id);
    let size_before = window.term_size();

    let mut asked = worker.ask(
        &[],
        &call(&[question("Scope", "Which scope?", false, &["Core", "All"])]),
    );

    window.shows("inspector-waiting-dot");
    assert!(
        !window.has("inspector-pane"),
        "arrival must not auto-open collapsed Inspector"
    );
    assert_eq!(
        window.focused().as_deref(),
        Some(term_id.as_str()),
        "arrival must not steal terminal focus"
    );
    assert_eq!(window.term_size(), size_before);

    // Keys typed while hidden must not answer or advance the waiting question.
    window.key(Key::Character("1".into()), Modifiers::default());
    window.key(Key::ArrowDown, Modifiers::default());
    window.key(Key::Enter, Modifiers::default());
    window.key(Key::Space, Modifiers::default());
    assert!(
        asked.try_wait().unwrap().is_none(),
        "hidden question must not consume keys meant for terminal"
    );

    // Opening Inspector while a question waits pins Questions unfolded without
    // stealing focus; folding Questions hides the options and restores the dot.
    window.press("inspector-toggle-btn");
    window.shows("inspector-pane");
    window.shows("ask-option-0");
    assert!(!window.has("inspector-waiting-dot"));
    assert_eq!(window.focused().as_deref(), Some(term_id.as_str()));
    window.press("inspector-section-questions");
    window.shows("inspector-waiting-dot");
    assert!(!window.has("ask-option-0"));

    // ⌘J explicitly unfolds Questions and focuses an option.
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-questions");
    assert!(window.inside("inspector-pane", "ask-panel"));
    assert_eq!(window.count_id("ask-panel"), 1);
    assert!(
        window
            .focused()
            .as_deref()
            .is_some_and(|id| id.starts_with("ask-option-")),
        "⌘J must focus waiting option: {:?}",
        window.focused()
    );
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn narrow_window_keeps_inspector_closed_until_explicit_open_as_overlay_without_resizing_terminal() {
    let mut window = Window::open(NARROW);
    let console = window.first_caller();
    let worker = window.open_tab(Some("narrow-worker"), false);
    designate_console(&mut window, 0);

    assert!(!window.has("inspector-pane"));
    let term_id = window.terminal_input_id(&console);
    let size_closed = window.term_size();

    let mut asked = worker.ask(
        &[],
        &call(&[question("Mode", "Select mode?", false, &["Fast", "Safe"])]),
    );
    window.shows("inspector-waiting-dot");
    assert!(!window.has("inspector-pane"));
    assert_eq!(window.term_size(), size_closed);

    // ⌘I stays enabled in narrow mode and opens a temporary right-side overlay without shrinking PTY.
    window.key(Key::Character("i".into()), meta());
    window.shows("inspector-pane");
    window.shows("inspector-return-btn");
    window.shows("inspector-close-btn");
    let overlay_bounds = window.bounds("inspector-pane");
    let term_bounds = window.bounds(&term_id);
    assert!(
        overlay_bounds.x + overlay_bounds.width <= NARROW.0 + 0.5,
        "narrow overlay right edge must stay within viewport: {overlay_bounds:?}"
    );
    assert!(
        overlay_bounds.width <= 320.5,
        "narrow overlay must not exceed 320px: {overlay_bounds:?}"
    );
    assert!(
        overlay_bounds.x > term_bounds.x,
        "narrow overlay must float on the right side: {overlay_bounds:?} vs {term_bounds:?}"
    );
    assert_eq!(
        window.term_size(),
        size_closed,
        "narrow overlay must not compress terminal cols/rows"
    );

    // Return closes the overlay and returns focus to terminal.
    window.press("inspector-return-btn");
    window.gone("inspector-pane");
    assert_eq!(window.focused().as_deref(), Some(term_id.as_str()));
    assert_eq!(window.term_size(), size_closed);
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn narrow_overlay_esc_follows_confirm_text_then_close_priority() {
    let mut window = Window::open(NARROW);
    let worker = window.first_caller();
    let console = window.open_tab(Some("console"), false);
    // Keep the question local by renaming tab 1 so no auto-console exists until designated below.
    window.rpc(
        "tab.rename",
        json!({ "session_id": console.session, "session_name": "ops" }),
    );
    let worker_term = window.terminal_input_id(&worker);
    let worker_screen_before = window.screen(&worker);
    let mut asked = worker.ask(
        &[],
        &call(&[question("Esc", "Check Esc?", false, &["Yes", "No"])]),
    );
    window.shows("inspector-waiting-dot");

    // Designate tab 1 as console so manual Forward confirmation is available.
    designate_console(&mut window, 1);
    window.focus_tab(&worker);

    // Open narrow overlay straight to Questions via ⌘J.
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    assert!(window.inside("inspector-pane", "ask-panel"));
    assert_eq!(window.count_id("ask-panel"), 1);

    // 1) Confirmation dialog closes first on Esc; overlay & draft stay open.
    window.write_own("draft-esc");
    window.press("ask-forward");
    window.shows("ask-forward-confirm");
    window.key(Key::Escape, Modifiers::default());
    window.gone("ask-forward-confirm");
    assert!(window.has("inspector-pane"), "overlay must stay open");
    assert_eq!(window.node_text("ask-own"), "draft-esc");

    // 2) Active text editing exits edit mode first on Esc; overlay & draft stay open.
    window.focus_id("ask-own");
    window.key(Key::Escape, Modifiers::default());
    assert_ne!(
        window.focused().as_deref(),
        Some("ask-own"),
        "Esc must blur text input first"
    );
    assert!(
        window.has("inspector-pane"),
        "first Esc from text edit must keep overlay open"
    );
    assert_eq!(window.node_text("ask-own"), "draft-esc");

    // 3) Next Esc closes narrow overlay and returns focus to terminal without leaking Esc.
    window.key(Key::Escape, Modifiers::default());
    window.gone("inspector-pane");
    assert_eq!(window.focused().as_deref(), Some(worker_term.as_str()));
    assert_eq!(window.screen(&worker), worker_screen_before);
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn multi_question_arrows_enter_and_draft_persist_across_pages_tabs_and_width_changes() {
    let mut window = Window::open(WIDE);
    let console = window.first_caller();
    let other = window.open_tab(Some("notes"), false);
    let mut asked = console.ask(
        &[],
        &call(&[
            question("Login", "Auth method?", false, &["Passkey", "Email"]),
            question("Checks", "Enable checks?", true, &["Audit", "Alert"]),
        ]),
    );

    // Wait for ask to arrive before pressing ⌘J.
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-questions");
    assert!(window.inside("inspector-pane", "ask-panel"));
    assert_eq!(window.count_id("ask-panel"), 1);

    // Wait past the 220ms Enter confirmation guard armed by ⌘J before pressing Enter.
    let_pass(&mut window, Duration::from_millis(260));
    window.key(Key::ArrowDown, Modifiers::default());
    window.key(Key::Enter, Modifiers::default());
    window.shows("ask-tab-0-done");
    assert_eq!(window.node_text("ask-question"), "Enable checks?");

    // ArrowLeft / ArrowRight switch back to Q1 and forward to Q2.
    window.key(Key::ArrowLeft, Modifiers::default());
    assert_eq!(window.node_text("ask-question"), "Auth method?");
    window.key(Key::ArrowRight, Modifiers::default());
    assert_eq!(window.node_text("ask-question"), "Enable checks?");
    window.write_own("persist-across-all");

    // Draft persists across folding and unfolding Questions (a pure Shell tab has no Processes section).
    assert!(
        !window.has("inspector-section-processes"),
        "pure shell tab has no Processes section"
    );
    window.press("inspector-section-questions");
    assert!(!window.has("ask-own"));
    window.press("inspector-section-questions");
    assert_eq!(window.node_text("ask-own"), "persist-across-all");

    // Draft persists across tab switches.
    window.focus_tab(&other);
    window.focus_tab(&console);
    if !window.has("inspector-questions") {
        window.press("inspector-section-questions");
    }
    assert_eq!(window.node_text("ask-own"), "persist-across-all");

    // Draft persists across Wide -> Narrow overlay -> Wide docked.
    window.resize(NARROW.0, NARROW.1);
    assert!(!window.has("inspector-pane"), "narrow auto-collapses");
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    assert!(window.inside("inspector-pane", "ask-panel"));
    assert_eq!(window.node_text("ask-own"), "persist-across-all");
    window.resize(WIDE.0, WIDE.1);
    window.shows("inspector-pane");
    assert!(window.inside("inspector-pane", "ask-panel"));
    assert_eq!(window.node_text("ask-own"), "persist-across-all");
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn two_path_cancellation_console_close_and_held_keys_respect_focus_and_guard() {
    let mut window = Window::open(WIDE);
    let console = window.first_caller();
    let w1 = window.open_tab(Some("auth-worker"), false);
    let w2 = window.open_tab(Some("billing-worker"), false);
    designate_console(&mut window, 0);

    // Wait for q1 to arrive before opening Questions, then send q2 and assert queue = 1 / 2.
    let mut q1 = w1.ask(
        &[],
        &call(&[question("First", "First q?", false, &["A", "B"])]),
    );
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-questions");
    assert!(window.inside("inspector-pane", "ask-panel"));
    assert_eq!(window.node_text("ask-queue-count"), "Pending 1 / 1");
    assert!(window.node_text("ask-source").contains("auth-worker"));

    let mut q2 = w2.ask(
        &[],
        &call(&[question("Second", "Second q?", false, &["C", "D"])]),
    );
    window.until("q2 queued", |w| {
        w.has("ask-queue-count") && w.node_text("ask-queue-count") == "Pending 1 / 2"
    });
    assert!(window
        .node_text("ask-queue-next")
        .contains("billing-worker"));

    // Path A: focus IS inside cancelled question q1 -> lock onto safe notice in Inspector.
    q1.kill().unwrap();
    q1.wait().unwrap();
    window.shows("ask-notice");
    assert!(window.inside("inspector-pane", "ask-notice"));
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Repeated Enter, Space, Tab, digit, arrow stay locked on ask-notice.
    // (The deterministic 500ms fresh-replacement timer guard is retained in src/ask/window.rs.)
    window.key_repeat(Key::Enter, Modifiers::default());
    window.key(Key::Space, Modifiers::default());
    window.key(Key::Tab, Modifiers::default());
    window.key(Key::Character("1".into()), Modifiers::default());
    window.key(Key::ArrowDown, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    assert!(q2.try_wait().unwrap().is_none(), "q2 must stay paused");

    // ⌘J unlocks and moves to q2; held Enter repeat on option must not submit.
    window.key(Key::Character("j".into()), meta());
    window.key_repeat(Key::Enter, Modifiers::default());
    assert!(
        q2.try_wait().unwrap().is_none(),
        "held Enter must not submit"
    );

    // Enqueue q3 and assert exact queue 1 / 2 with auth-worker preview before cancelling q2.
    let q3 = w1.ask(
        &[],
        &call(&[question("Third", "Third q?", false, &["E", "F"])]),
    );
    window.until("q3 queued", |w| {
        w.has("ask-queue-count") && w.node_text("ask-queue-count") == "Pending 1 / 2"
    });
    assert!(window.node_text("ask-queue-next").contains("auth-worker"));

    // Path B: focus in terminal when caller cancels -> never steal focus; notice still visible.
    let console_term = window.terminal_input_id(&console);
    window.focus_id(&console_term);
    q2.kill().unwrap();
    q2.wait().unwrap();
    window.shows("ask-notice");
    assert!(window.inside("inspector-pane", "ask-notice"));
    assert_eq!(
        window.focused().as_deref(),
        Some(console_term.as_str()),
        "Path B must not steal focus from terminal"
    );

    // Console close returns remaining q3 to w1 without stealing focus into answering controls.
    window.rpc(
        "tab.close",
        json!({ "session_id": console.session, "force": true }),
    );
    window.focus_tab(&w1);
    if !window.has("inspector-questions") {
        window.press("inspector-section-questions");
    }
    window.shows("ask-returned");
    assert!(window.inside("inspector-pane", "ask-panel"));
    let after_return_focus = window.focused();
    assert!(
        after_return_focus.as_deref() != Some("ask-send")
            && after_return_focus.as_deref() != Some("ask-option-0"),
        "returning question must not steal focus into answering controls: {after_return_focus:?}"
    );
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(q3),
        json!({"result": "answered", "answers": [{"name": "Third", "chosen": ["E"], "own": null}]})
    );
}
