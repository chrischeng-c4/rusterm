//! Isolated headless RED tests for three #501/#504 Inspector Questions guard gaps:
//!
//! 1. `ask-go-console` must unlock a safe cancellation notice and arm the 220ms
//!    confirmation guard for both locked and unlocked destinations so immediate
//!    `Enter`/`Space` cannot misfire (`src/ask/panel.rs:1614-1635`).
//! 2. Clicking the `Questions` tab from another Inspector page must focus
//!    `ask-notice` and block stray keys while Path B `notice_locked` is active,
//!    and stay on the terminal when unlocked (`src/process_page.rs:253-264`).
//! 3. Clicking `ask-notice-dismiss` in narrow overlay mode must close the
//!    overlay and return focus to the terminal, matching `Esc`
//!    (`src/ask/panel.rs:1770-1778`).
//!
//! Uses synthetic data and isolated temporary sockets/homes only.

#[path = "support/home.rs"]
mod home;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::cli::send_request;
use rusterm::daemon::{DaemonEvent, DaemonServer};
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
        "/tmp/rt-iqg-{label}-{}-{n}.sock",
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
}

struct Window {
    harness: Harness,
    socket: PathBuf,
}

impl Window {
    fn open(size: (f32, f32)) -> Self {
        Self::open_with_clock(size, socket_path("no-daemon"), None)
    }

    fn open_with(size: (f32, f32), daemon: PathBuf) -> Self {
        Self::open_with_clock(size, daemon, None)
    }

    fn open_with_clock(
        size: (f32, f32),
        daemon: PathBuf,
        clock: Option<Arc<Mutex<Instant>>>,
    ) -> Self {
        let socket = socket_path("window");
        let for_app = socket.clone();
        let clipboard = Clipboard::memory();
        let notifier: Arc<dyn rusterm::notify::Notifier> = Arc::new(NoopNotifier);
        let harness = Harness::open(size.0, size.1, move |wake| {
            if let Some(clock) = clock.clone() {
                rusterm::clock_of_the_next_window(move || *clock.lock().unwrap());
            }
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
            if let (Some(session), Some(profile)) =
                (tab["session_id"].as_u64(), tab["profile_id"].as_str())
            {
                return Caller {
                    socket: self.socket.clone(),
                    session,
                    profile: profile.to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "first shell did not start");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    fn open_tab(&mut self, session_name: &str) -> Caller {
        let opened = self.rpc(
            "tab.open",
            json!({ "session_name": session_name, "focus": false }),
        );
        let session = opened["session_id"].as_u64().expect("session_id");
        let deadline = Instant::now() + LIMIT;
        loop {
            let status = self.rpc("tab.status", json!({ "session_id": session }));
            if let Some(profile) = status["profile_id"].as_str() {
                return Caller {
                    socket: self.socket.clone(),
                    session,
                    profile: profile.to_owned(),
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

    fn has(&self, id: &str) -> bool {
        self.harness.runtime().dom().by_id(id).is_some()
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

    fn open_questions(&mut self) {
        if !self.has("inspector-pane") {
            self.press("inspector-toggle-btn");
        }
        self.shows("inspector-pane");
        self.shows("inspector-section-questions");
        if !self.has("inspector-questions") {
            self.press("inspector-section-questions");
        }
        self.shows("inspector-questions");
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

    fn focused(&self) -> Option<String> {
        self.harness.runtime().focused().map(str::to_owned)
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

    fn key_raw(&mut self, key: Key, modifiers: Modifiers) {
        let press = KeyPress::new(key, modifiers);
        self.harness.runtime_mut().key(&press).expect("key");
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
    fn ask(&self, question: &Value) -> Child {
        let mut cmd = Command::new(BIN);
        cmd.alone();
        cmd.env("RUSTERM_SOCKET", &self.socket)
            .env("RUSTERM_SESSION_ID", self.session.to_string())
            .env("RUSTERM_PROFILE_ID", &self.profile)
            .arg("ask")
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

fn question(name: &str, text: &str, labels: &[&str]) -> Value {
    json!({
        "questions": [{
            "name": name,
            "question": text,
            "options": labels
                .iter()
                .map(|l| json!({"label": l, "description": format!("About {l}.")}))
                .collect::<Vec<_>>(),
        }]
    })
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
fn go_to_console_unlocks_notice_and_arms_220ms_guard_for_both_locked_and_unlocked() {
    let t0 = Instant::now();
    let now = Arc::new(Mutex::new(t0));
    let mut window =
        Window::open_with_clock(WIDE, socket_path("no-daemon"), Some(Arc::clone(&now)));
    let console = window.first_caller();
    let w1 = window.open_tab("auth-worker");
    let w2 = window.open_tab("billing-worker");
    designate_console(&mut window, 0);

    // Part A — locked destination: kill q1 while q2 waits behind ask-notice.
    let mut q1 = w1.ask(&question("First", "First locked?", &["A", "B"]));
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), meta());
    window.shows("ask-panel");
    let mut q2 = w2.ask(&question("Second", "Second after lock?", &["C", "D"]));
    window.until("q2 queued", |w| {
        w.has("ask-queue-count") && w.node_text("ask-queue-count") == "Pending 1 / 2"
    });
    q1.kill().unwrap();
    q1.wait().unwrap();
    window.shows("ask-notice");
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Navigate from worker origin card via `ask-go-console`.
    window.focus_tab(&w2);
    window.open_questions();
    window.shows("ask-forwarded");
    *now.lock().unwrap() = t0;
    window.press("ask-go-console");
    window.harness.draw();

    // Must unlock into q2's option AND arm the 220ms confirmation guard so
    // immediate Enter/Space do not pick/advance right after arrival.
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-0"),
        "ask-go-console must unlock safe notice into option focus"
    );
    *now.lock().unwrap() = t0 + Duration::from_millis(219);
    window.key_raw(Key::Enter, Modifiers::default());
    window.key_raw(Key::Space, Modifiers::default());
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-0"),
        "immediate Enter/Space right after ask-go-console must be blocked by 220ms guard"
    );
    assert!(q2.try_wait().unwrap().is_none());

    // After the guard passes, answering q2 succeeds cleanly.
    *now.lock().unwrap() = t0 + Duration::from_millis(220);
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q2)["answers"][0]["chosen"], json!(["C"]));
    window.press("ask-notice-dismiss");

    // Part B — unlocked destination: no cancellation notice lock present.
    let mut q3 = w1.ask(&question("Third", "Unlocked jump?", &["E", "F"]));
    window.until("q3 shown", |w| {
        w.has("ask-panel") && w.node_text("ask-question") == "Unlocked jump?"
    });
    window.focus_tab(&w1);
    window.open_questions();
    window.shows("ask-forwarded");
    let t1 = t0 + Duration::from_secs(1);
    *now.lock().unwrap() = t1;
    window.press("ask-go-console");
    window.harness.draw();

    assert_eq!(window.focused().as_deref(), Some("ask-option-0"));
    *now.lock().unwrap() = t1 + Duration::from_millis(219);
    window.key_raw(Key::Enter, Modifiers::default());
    window.key_raw(Key::Space, Modifiers::default());
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-0"),
        "unlocked ask-go-console must also arm 220ms guard against immediate Enter/Space"
    );
    assert!(q3.try_wait().unwrap().is_none());

    *now.lock().unwrap() = t1 + Duration::from_millis(220);
    window.press("ask-option-1");
    window.press("ask-send");
    assert_eq!(window.answer_of(q3)["answers"][0]["chosen"], json!(["F"]));
    let _ = console;
}

fn daemon_that_hears(label: &str) -> (DaemonServer, PathBuf, mpsc::Receiver<Vec<u64>>) {
    let socket = socket_path(label);
    let daemon = DaemonServer::start(socket.clone()).expect("a daemon");
    let (heard, asking) = mpsc::channel();
    daemon.state().add_event_listener(Arc::new(move |event| {
        if let DaemonEvent::AskingChanged { sessions } = event {
            let _ = heard.send(sessions);
        }
    }));
    (daemon, socket, asking)
}

fn hears(window: &mut Window, asking: &mpsc::Receiver<Vec<u64>>, wanted: &[u64]) {
    let deadline = Instant::now() + LIMIT;
    let mut last = None;
    let mut want_sorted = wanted.to_vec();
    want_sorted.sort_unstable();
    loop {
        window.harness.draw();
        window.harness.take_wake(Duration::from_millis(10));
        if let Some(next) = asking.try_iter().last() {
            let mut sorted = next;
            sorted.sort_unstable();
            last = Some(sorted);
        }
        if last.as_deref() == Some(want_sorted.as_slice()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected asking {want_sorted:?}, heard {last:?}"
        );
    }
}

#[test]
fn switching_to_questions_focuses_locked_notice_and_blocks_keys_while_unlocked_stays_on_terminal() {
    let (daemon, daemon_socket, asking) = daemon_that_hears("questions-focus");
    let mut window = Window::open_with(WIDE, daemon_socket);
    let console = window.first_caller();
    let console_term = format!("terminal-input-{}", console.session);
    let w1 = window.open_tab("auth-worker");
    let w2 = window.open_tab("billing-worker");
    designate_console(&mut window, 0);
    hears(&mut window, &asking, &[]);

    // Queue q1 and q2 on console, switch to Overview, and focus console terminal.
    let mut q1 = w1.ask(&question("First", "First q?", &["A", "B"]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let mut q2 = w2.ask(&question("Second", "Second q?", &["C", "D"]));
    window.until("q2 queued", |w| {
        w.has("ask-queue-count") && w.node_text("ask-queue-count") == "Pending 1 / 2"
    });
    hears(
        &mut window,
        &asking,
        &[console.session, w1.session, w2.session],
    );
    // Fold Questions and move focus to the terminal.
    window.press("inspector-section-questions");
    window.focus_id(&console_term);

    // Path B: caller cancels while Questions is folded and focus is in terminal ->
    // focus stays on terminal. Under #539 Rule 6, the next queued question (q2)
    // unfolds Questions again without stealing focus (and with no waiting dot).
    q1.kill().unwrap();
    q1.wait().unwrap();
    hears(&mut window, &asking, &[console.session, w2.session]);
    window.shows("ask-notice");
    assert!(!window.has("inspector-waiting-dot"));
    assert_eq!(
        window.focused().as_deref(),
        Some(console_term.as_str()),
        "Path B cancel while Questions is folded must not steal focus from terminal"
    );

    // Folding Questions again shows the waiting dot; unfolding it while Path B
    // notice_locked is active must focus `ask-notice` and trap stray keys so q2
    // cannot be answered.
    window.press("inspector-section-questions");
    window.shows("inspector-waiting-dot");
    window.press("inspector-section-questions");
    window.shows("ask-notice");
    window.harness.settle(Duration::from_millis(50), LIMIT);
    window.harness.draw();
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-notice"),
        "unfolding Questions with active Path B lock must focus ask-notice"
    );
    window.key(Key::Enter, Modifiers::default());
    window.key(Key::Space, Modifiers::default());
    window.key(Key::Tab, Modifiers::default());
    window.key(Key::Character("1".into()), Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    assert!(q2.try_wait().unwrap().is_none(), "q2 must stay locked");

    // Unlock via ⌘J, answer q2, and clear the notice.
    window.key(Key::Character("j".into()), meta());
    let_pass(&mut window, Duration::from_millis(260));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q2)["answers"][0]["chosen"], json!(["C"]));
    window.press("ask-notice-dismiss");

    // Unlocked case: switching from Overview to Questions leaves focus on terminal.
    let mut q3 = w1.ask(&question("Third", "Unlocked q?", &["E", "F"]));
    window.until("q3 shown", |w| {
        w.has("ask-panel") && w.node_text("ask-question") == "Unlocked q?"
    });
    window.press("inspector-section-questions");
    window.focus_id(&console_term);
    window.press("inspector-section-questions");
    window.shows("ask-panel");
    window.harness.settle(Duration::from_millis(50), LIMIT);
    window.harness.draw();
    assert_eq!(
        window.focused().as_deref(),
        Some(console_term.as_str()),
        "switching to Questions without notice lock must keep terminal focus"
    );
    let _ = q3.kill();
    let _ = q3.wait();
    drop(daemon);
}

#[test]
fn narrow_overlay_dismiss_notice_closes_overlay_and_returns_focus_to_terminal() {
    let mut window = Window::open(NARROW);
    let caller = window.first_caller();
    let term_id = format!("terminal-input-{}", caller.session);

    let mut asked = caller.ask(&question("Narrow", "Cancel in narrow?", &["Yes", "No"]));
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");

    asked.kill().unwrap();
    asked.wait().unwrap();
    window.shows("ask-notice");
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Dismissing the notice inside narrow overlay must behave like Esc:
    // remove the notice, close the overlay, and return focus to the terminal.
    window.press("ask-notice-dismiss");
    window.gone("ask-notice");
    window.gone("inspector-pane");
    assert_eq!(
        window.focused().as_deref(),
        Some(term_id.as_str()),
        "dismissing notice in narrow overlay must close overlay and focus terminal"
    );
}

fn assert_shortcut_hint_untruncated(size: (f32, f32)) {
    use surface::TextMeasurer as _;

    let multi_q = json!({
        "questions": [
            {
                "name": "Flags",
                "question": "Which flags should be enabled?",
                "multiple": true,
                "options": [
                    {"label": "Alpha", "description": "First option."},
                    {"label": "Beta", "description": "Second option."},
                    {"label": "Gamma", "description": "Third option."},
                    {"label": "Delta", "description": "Fourth option."}
                ]
            },
            {
                "name": "Mode",
                "question": "Which mode?",
                "multiple": false,
                "options": [
                    {"label": "Safe", "description": "Safe mode."},
                    {"label": "Fast", "description": "Fast mode."}
                ]
            }
        ]
    });

    let mut window = Window::open(size);
    let caller = window.first_caller();
    let mut asked = caller.ask(&multi_q);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    let mut fonts = surface_wgpu::TextSystem::default();
    for font in rusterm::fonts() {
        fonts.add_font(font);
    }

    let runtime = window.harness.runtime_mut();
    runtime.set_viewport(size.0, size.1).expect("viewport");
    for _ in 0..4 {
        runtime
            .render_extended(size.0, size.1, &mut fonts)
            .expect("frame");
    }

    let dom = runtime.dom();
    let layout = runtime.computed().expect("layout");
    let panel_node = dom.by_id("ask-panel").expect("ask-panel");
    let panel_bounds = layout.nodes[panel_node.index()].bounds;

    // Locate the rendered shortcut hint node strictly inside `ask-panel`
    // by its real text content (includes advance + Esc hints).
    let mut found_hint = None;
    let mut stack = vec![panel_node];
    while let Some(cur) = stack.pop() {
        let d = dom.get(cur).expect("descendant");
        let text = d
            .text_value()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| d.name());
        if text.contains("Pick & next") && text.contains("Esc Terminal") {
            found_hint = Some((
                text.to_owned(),
                layout.nodes[cur.index()].bounds,
                d.style().text_style(),
                d.text_wrap_mode(),
            ));
            break;
        }
        stack.extend(dom.children(cur));
    }

    let (hint_text, hint_bounds, hint_style, hint_wrap) =
        found_hint.expect("shortcut hint containing advance and Esc must render in ask-panel");
    assert!(
        hint_bounds.width > 0.,
        "{size:?}: shortcut hint has zero width: {hint_bounds:?}"
    );
    let (single_w, _) = fonts.measure_text(&hint_text, &hint_style, None);
    let (_, wrapped_h) =
        fonts.measure_text(&hint_text, &hint_style, Some(hint_bounds.width.max(1.)));

    // When the single-line text exceeds its box width, wrapping must be enabled
    // explicitly and any line limit must accommodate the full wrapped line count
    // (prevents a fake-green fix that leaves wrap unset or clamps lines).
    if single_w > hint_bounds.width {
        let wrap =
            hint_wrap.expect("shortcut hint exceeds box width and must explicitly enable wrapping");
        let (_, one_line_h) = fonts.measure_text("A", &hint_style, None);
        let needed_lines = (wrapped_h / one_line_h.max(1.)).ceil() as u16;
        if let Some(limit) = wrap.line_limit() {
            assert!(
                limit >= needed_lines,
                "{size:?}: shortcut hint needs {needed_lines} lines (wrapped_h={wrapped_h:.1}, one_line_h={one_line_h:.1}) but max_lines={limit}"
            );
        }
    }

    // The rendered hint box must be tall enough to show the entire text
    // without single-line ellipsis truncation at the actual column width.
    assert!(
        hint_bounds.height + 1. >= wrapped_h,
        "{size:?}: shortcut hint truncates ({hint_text:?}): bounds={hint_bounds:?}, single_line_w={single_w:.1}, wrapped_h={wrapped_h:.1}"
    );
    assert!(
        hint_bounds.y + hint_bounds.height <= panel_bounds.y + panel_bounds.height
            && hint_bounds.y + hint_bounds.height <= size.1,
        "{size:?}: shortcut hint clipped: {hint_bounds:?} in {panel_bounds:?}"
    );

    // Footer buttons must also remain unclipped inside the panel and viewport.
    for id in ["ask-fold", "ask-close", "ask-own", "ask-send"] {
        let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
        let at = layout.nodes[node.index()].bounds;
        assert!(
            at.x >= panel_bounds.x
                && at.x + at.width <= panel_bounds.x + panel_bounds.width
                && at.y >= panel_bounds.y
                && at.y + at.height <= panel_bounds.y + panel_bounds.height
                && at.y + at.height <= size.1,
            "{size:?} {id}: {at:?} in {panel_bounds:?}"
        );
    }

    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn shortcut_hint_fits_without_truncation_in_wide_inspector() {
    assert_shortcut_hint_untruncated(WIDE);
}

#[test]
fn shortcut_hint_fits_without_truncation_in_short_narrow_overlay() {
    assert_shortcut_hint_untruncated((900., 600.));
}

/// Dedicated real-font headless host for the ultra-narrow overlay tests.
/// Uses `rusterm::live_app_with_daemon_and_control` (`weave_desktop::WeaveApp`)
/// — never spawning a daemon — and `surface_wgpu::TextSystem` with
/// `rusterm::fonts()` from frame 0 so Surface's layout cache and focus reveal
/// never see Weave's fixed 8×16 stub measurer.
struct RealFontWindow {
    size: (f32, f32),
    fonts: surface_wgpu::TextSystem,
    runtime: surface_app::Runtime<weave_desktop::WeaveApp>,
    wakes: mpsc::Receiver<()>,
    socket: PathBuf,
}

impl RealFontWindow {
    fn open(size: (f32, f32)) -> Self {
        Self::open_with_script(size, None)
    }

    fn open_with_script(size: (f32, f32), script: Option<&str>) -> Self {
        let daemon = socket_path("no-daemon");
        let socket = socket_path("window");
        let for_app = socket.clone();
        let clipboard = Clipboard::memory();
        let notifier: Arc<dyn rusterm::notify::Notifier> = Arc::new(NoopNotifier);
        let (wake, wakes) = mpsc::channel();
        let mut fonts = surface_wgpu::TextSystem::default();
        for font in rusterm::fonts() {
            fonts.add_font(font);
        }
        let script = script.map(str::to_owned);
        let app = rusterm::live_app_with_daemon_and_control(
            move || {
                let _ = wake.send(());
            },
            move || {
                let mut options = SpawnOptions::new("/bin/sh", "/tmp")
                    .env("PATH", "/usr/bin:/bin")
                    .env("PS1", "$ ");
                if let Some(script) = &script {
                    options = options.args(["-c", script]);
                }
                options.alone();
                Ok(Launch {
                    options,
                    fallback: false,
                })
            },
            clipboard,
            None,
            notifier,
            daemon,
            Some(for_app),
        );
        let mut runtime =
            surface_app::Runtime::<weave_desktop::WeaveApp>::new(app).expect("first view");
        runtime.set_viewport(size.0, size.1).expect("viewport");
        let mut window = Self {
            size,
            fonts,
            runtime,
            wakes,
            socket,
        };
        window.draw();
        // Wait for the private control socket to bind while serving wakes (bounded by LIMIT).
        let deadline = Instant::now() + LIMIT;
        while !window.socket.exists() {
            assert!(
                Instant::now() < deadline,
                "{size:?}: control socket did not appear"
            );
            window.serve(Duration::from_millis(10));
        }
        window
    }

    fn draw(&mut self) {
        let mut left = 8;
        loop {
            self.runtime
                .render_extended(self.size.0, self.size.1, &mut self.fonts)
                .expect("frame");
            left -= 1;
            if left == 0 || !self.runtime.needs_frame() {
                break;
            }
        }
    }

    fn serve(&mut self, limit: Duration) -> bool {
        if self.wakes.recv_timeout(limit).is_err() {
            return false;
        }
        while self.wakes.try_recv().is_ok() {}
        self.runtime.wake().expect("wake");
        self.draw();
        true
    }

    fn serve_for(&mut self, span: Duration) {
        let end = Instant::now() + span;
        while Instant::now() < end {
            self.serve(Duration::from_millis(10));
        }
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
            self.serve(Duration::from_millis(10));
        }
    }

    fn first_caller(&mut self) -> Caller {
        let deadline = Instant::now() + LIMIT;
        loop {
            let tabs = self.rpc("tab.list", json!({}));
            let tab = &tabs["tabs"][0];
            if let (Some(session), Some(profile)) =
                (tab["session_id"].as_u64(), tab["profile_id"].as_str())
            {
                return Caller {
                    socket: self.socket.clone(),
                    session,
                    profile: profile.to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "first shell did not start");
            self.serve(Duration::from_millis(20));
        }
    }

    fn has(&self, id: &str) -> bool {
        self.runtime.dom().by_id(id).is_some()
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + LIMIT;
        loop {
            self.draw();
            if done(self) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            self.serve(Duration::from_millis(10));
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
        while let Err(why) = self.runtime.activate(id) {
            assert!(Instant::now() < deadline, "{id}: {why:?}");
            self.serve(Duration::from_millis(20));
            self.draw();
        }
        self.draw();
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        let press = KeyPress::new(key, modifiers);
        if modifiers.meta {
            assert!(self.runtime.shortcut(&press).expect("shortcut"));
        } else {
            self.runtime.key(&press).expect("key");
        }
        self.draw();
    }

    fn focused(&self) -> Option<String> {
        self.runtime.focused().map(str::to_owned)
    }

    fn term_size(&mut self) -> (u32, u32) {
        let deadline = Instant::now() + LIMIT;
        let mut prev: Option<(u32, u32)> = None;
        loop {
            self.draw();
            let mut found = None;
            let dom = self.runtime.dom();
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
            assert!(
                Instant::now() < deadline,
                "{:?}: no stable terminal size readout",
                self.size
            );
            self.serve(Duration::from_millis(10));
        }
    }

    fn answer_of(&mut self, mut child: Child) -> Value {
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = child.try_wait().expect("child") {
                break status;
            }
            assert!(Instant::now() < deadline, "command did not finish");
            self.serve(Duration::from_millis(10));
            self.draw();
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
        assert_eq!(status.code().unwrap_or(-1), 0, "{err}");
        serde_json::from_str(&out).unwrap_or_else(|why| panic!("{why}: {out}"))
    }
}

fn assert_ultra_narrow_overlay_reachable(size: (f32, f32)) {
    let mut window = RealFontWindow::open(size);
    let caller = window.first_caller();
    let term_id = format!("terminal-input-{}", caller.session);
    let size_before = window.term_size();

    let asked = caller.ask(&question(
        "NarrowCheck",
        "Proceed with deploy?",
        &["Ship", "Hold"],
    ));
    window.shows("inspector-waiting-dot");
    // Open the collapsed narrow overlay explicitly via ⌘J.
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");

    let mut scroll_before_focus: Option<String> = None;

    let mut check_layout = |window: &mut RealFontWindow,
                            focused_opt: Option<&str>,
                            check_send_hit: bool| {
        window.draw();

        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let pane_node = dom.by_id("inspector-pane").expect("inspector-pane");
        let panel_node = dom.by_id("ask-panel").expect("ask-panel");
        let pane_bounds = layout.nodes[pane_node.index()].bounds;
        let panel_bounds = layout.nodes[panel_node.index()].bounds;
        let main_bounds = dom.by_id("main").map(|n| layout.nodes[n.index()].bounds);
        let sidebar_bounds = dom.by_id("sidebar").map(|n| layout.nodes[n.index()].bounds);

        let describe_scroll = |scroll_id: surface::NodeId| {
            let sd = dom.get(scroll_id).expect("scroll node");
            let style = sd.style();
            let b = layout.nodes[scroll_id.index()].bounds;
            let extent = surface::scroll_extent(dom, layout, scroll_id);
            let scroll_y = style.scroll_y;
            let padding = style.effective_padding();
            let border = style.border_edges;
            let child_bounds: Vec<_> = dom
                .children(scroll_id)
                .map(|c| {
                    let cd = dom.get(c).expect("scroll child");
                    format!(
                        "{}({:?})={:?}",
                        cd.stable_id().unwrap_or("-"),
                        cd.name(),
                        layout.nodes[c.index()].bounds
                    )
                })
                .collect();
            format!(
                "scroll={} bounds={b:?} clip={} scroll_y={scroll_y:?} extent={extent:?} padding={padding:?} border={border:?} children={child_bounds:?}",
                sd.stable_id().unwrap_or("-"),
                style.clip
            )
        };

        if focused_opt.is_none() {
            let mut found_scroll = None;
            let mut stack = vec![panel_node];
            while let Some(cur) = stack.pop() {
                let d = dom.get(cur).expect("panel descendant");
                if d.stable_id()
                    .is_some_and(|id| id.starts_with("ask-scroll-"))
                    || d.name() == "The question and its answers"
                {
                    found_scroll = Some(cur);
                    break;
                }
                stack.extend(dom.children(cur));
            }
            scroll_before_focus = found_scroll.map(describe_scroll);
        }

        // Intersect the viewport with every actual ancestor of `node` whose style sets `clip`.
        // Does not assume `#main` is an ancestor, so a root/window-level overlay fix passes.
        let effective_clip_for = |node: surface::NodeId| {
            let (mut left, mut top, mut right, mut bottom) = (0.0_f32, 0.0_f32, size.0, size.1);
            let mut cur = dom.get(node).expect("node").parent();
            while let Some(anc) = cur {
                let data = dom.get(anc).expect("ancestor");
                if data.style().clip {
                    let b = layout.nodes[anc.index()].bounds;
                    left = left.max(b.x);
                    top = top.max(b.y);
                    right = right.min(b.x + b.width);
                    bottom = bottom.min(b.y + b.height);
                }
                cur = data.parent();
            }
            (left, top, right, bottom)
        };

        let is_same_or_descendant = |mut candidate: surface::NodeId, target: surface::NodeId| loop {
            if candidate == target {
                return true;
            }
            let Some(parent) = dom.get(candidate).expect("hit candidate").parent() else {
                return false;
            };
            candidate = parent;
        };

        let pane_clip = effective_clip_for(pane_node);
        assert!(
            pane_clip.2 > pane_clip.0 && pane_clip.3 > pane_clip.1,
            "{size:?}: empty effective clip {pane_clip:?} (pane={pane_bounds:?}, main={main_bounds:?}, sidebar={sidebar_bounds:?})"
        );

        let check_inside = |label: &str, node: surface::NodeId| {
            let at = layout.nodes[node.index()].bounds;
            let (clip_left, clip_top, clip_right, clip_bottom) = effective_clip_for(node);
            if !(at.width > 0.
                && at.height > 0.
                && at.x >= clip_left - 0.5
                && at.x + at.width <= clip_right + 0.5
                && at.y >= clip_top - 0.5
                && at.y + at.height <= clip_bottom + 0.5)
            {
                let focused = window.runtime.focused().map(str::to_owned);
                let mut ancestors = Vec::new();
                let mut scroll_info = String::new();
                let mut cur = dom.get(node).expect("node").parent();
                while let Some(anc) = cur {
                    let data = dom.get(anc).expect("ancestor");
                    let b = layout.nodes[anc.index()].bounds;
                    let id = data.stable_id().unwrap_or("-");
                    let clip = data.style().clip;
                    ancestors.push(format!("{id}({:?}) clip={clip} bounds={b:?}", data.name()));
                    if id.starts_with("ask-scroll-")
                        || data.name() == "The question and its answers"
                    {
                        scroll_info = describe_scroll(anc);
                    }
                    cur = data.parent();
                }
                let cx = at.x + at.width * 0.5;
                let cy = at.y + at.height * 0.5;
                let hit = layout.hit_test(dom, cx, cy).map(|h| {
                    let hd = dom.get(h).expect("hit node");
                    format!(
                        "{h:?} id={} name={:?} bounds={:?}",
                        hd.stable_id().unwrap_or("-"),
                        hd.name(),
                        layout.nodes[h.index()].bounds
                    )
                });
                panic!(
                    "{size:?}: {label} clipped outside ancestor clip/viewport: bounds={at:?}, bottom={:.3}, clip=({clip_left:.3},{clip_top:.3})..({clip_right:.3},{clip_bottom:.3}), focused={focused:?}, hit_center=({cx:.3},{cy:.3})->{hit:?}, before_focus={scroll_before_focus:?}, after_focus={scroll_info}, ancestors={ancestors:?}, main={main_bounds:?}, sidebar={sidebar_bounds:?}, pane={pane_bounds:?}, panel={panel_bounds:?}",
                    at.y + at.height
                );
            }
            at
        };

        let check_hit = |label: &str, node: surface::NodeId, at: surface::Rect| {
            let cx = at.x + at.width * 0.5;
            let cy = at.y + at.height * 0.5;
            let hit = layout.hit_test(dom, cx, cy);
            assert!(
                hit.is_some_and(|h| is_same_or_descendant(h, node)),
                "{size:?}: {label} center ({cx:.1},{cy:.1}) hit {hit:?} instead of self/descendant (bounds={at:?})"
            );
        };

        // Pinned pane, panel, and footer/header controls must always stay fully unclipped.
        check_inside("inspector-pane", pane_node);
        check_inside("ask-panel", panel_node);

        for id in [
            "inspector-close-btn",
            "ask-fold",
            "ask-close",
            "ask-first",
            "ask-own",
            "ask-send",
        ] {
            let node = dom.by_id(id).unwrap_or_else(|| panic!("{size:?}: no {id}"));
            let at = check_inside(id, node);
            if id != "ask-send" || check_send_hit {
                check_hit(id, node, at);
            }
        }

        // Scrollable prompt is checked on initial open (before scrolling down to lower options).
        if focused_opt.is_none() {
            let question_node = dom
                .by_id("ask-question")
                .unwrap_or_else(|| panic!("{size:?}: no ask-question"));
            check_inside("ask-question", question_node);
        }

        // Each scrollable option is verified fully inside its true ancestor clip
        // and hittable when focused into view (docs/inspector-questions.md:35).
        if let Some(opt_id) = focused_opt {
            let node = dom
                .by_id(opt_id)
                .unwrap_or_else(|| panic!("{size:?}: no {opt_id}"));
            let at = check_inside(opt_id, node);
            check_hit(opt_id, node, at);
        }
    };

    // Initial open: verify pinned pane/panel/footer/header, prompt, and hit_test enabled chrome.
    check_layout(&mut window, None, false);
    assert_eq!(
        window.term_size(),
        size_before,
        "{size:?}: opening narrow overlay must not resize PTY"
    );

    // Focus each scrollable option one by one with the same real TextSystem used since frame 0.
    window.serve_for(Duration::from_millis(260));
    check_layout(&mut window, None, false);
    for (digit, opt_id) in [("1", "ask-option-0"), ("2", "ask-option-1")] {
        window.key(Key::Character(digit.into()), Modifiers::default());
        assert_eq!(window.focused().as_deref(), Some(opt_id));
        check_layout(&mut window, Some(opt_id), false);
    }

    // Select `ask-option-0` so `ask-send` becomes enabled, then verify `ask-send` hit_test too.
    window.key(Key::Character("1".into()), Modifiers::default());
    window.press("ask-option-0");
    check_layout(&mut window, Some("ask-option-0"), true);

    window.press("ask-send");
    assert_eq!(
        window.answer_of(asked)["answers"][0]["chosen"],
        json!(["Ship"])
    );
    window.press("inspector-close-btn");
    window.gone("inspector-pane");
    assert_eq!(
        window.term_size(),
        size_before,
        "{size:?}: closing narrow overlay must not resize PTY"
    );
    assert_eq!(
        window.focused().as_deref(),
        Some(term_id.as_str()),
        "{size:?}: closing overlay must return focus to terminal"
    );
}

#[test]
fn ultra_narrow_overlay_500x700_stays_unclipped_and_answers_and_returns() {
    assert_ultra_narrow_overlay_reachable((500., 700.));
}

#[test]
fn ultra_narrow_overlay_320x640_stays_unclipped_and_answers_and_returns() {
    assert_ultra_narrow_overlay_reachable((320., 640.));
}

#[test]
fn narrow_overlay_blocks_clicks_to_sidebar_controls_behind_panel() {
    let size = (320., 640.);
    let mut window = RealFontWindow::open(size);
    let caller = window.first_caller();
    let mut asked = caller.ask(&question(
        "HitGuard",
        "Overlay click shield?",
        &["Alpha", "Beta"],
    ));
    window.shows("inspector-waiting-dot");

    let is_same_or_descendant =
        |dom: &surface::MicroDom, mut candidate: surface::NodeId, target: surface::NodeId| loop {
            if candidate == target {
                return true;
            }
            let Some(parent) = dom.get(candidate).expect("hit candidate").parent() else {
                return false;
            };
            candidate = parent;
        };

    // Exact rounded-rect check matching `inspector-pane`'s `radius(16.)`.
    let in_solid_rounded_rect = |x: f32, y: f32, r: surface::Rect, radius: f32| {
        if x < r.x || x > r.x + r.width || y < r.y || y > r.y + r.height {
            return false;
        }
        let left_cx = r.x + radius;
        let right_cx = r.x + r.width - radius;
        let top_cy = r.y + radius;
        let bot_cy = r.y + r.height - radius;
        if x < left_cx && y < top_cy {
            (x - left_cx).hypot(y - top_cy) <= radius
        } else if x > right_cx && y < top_cy {
            (x - right_cx).hypot(y - top_cy) <= radius
        } else if x < left_cx && y > bot_cy {
            (x - left_cx).hypot(y - bot_cy) <= radius
        } else if x > right_cx && y > bot_cy {
            (x - right_cx).hypot(y - bot_cy) <= radius
        } else {
            true
        }
    };

    // 1. Collect enabled, hittable interactive controls inside `#sidebar` while overlay is closed.
    //    Prefer workspace buttons over settings so we verify no accidental workspace switch first.
    let mut sidebar_controls: Vec<(String, surface::NodeId, surface::Rect)> = {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let sidebar = dom.by_id("sidebar").expect("sidebar");
        let mut found = Vec::new();
        let mut stack = vec![sidebar];
        while let Some(cur) = stack.pop() {
            let d = dom.get(cur).expect("sidebar descendant");
            if d.role() == surface::Role::Button {
                let b = layout.nodes[cur.index()].bounds;
                if b.width > 4. && b.height > 4. {
                    let cx = b.x + b.width * 0.5;
                    let cy = b.y + b.height * 0.5;
                    if layout
                        .hit_test(dom, cx, cy)
                        .is_some_and(|h| is_same_or_descendant(dom, h, cur))
                    {
                        found.push((d.stable_id().unwrap_or(d.name()).to_owned(), cur, b));
                    }
                }
            }
            stack.extend(dom.children(cur));
        }
        found
    };
    sidebar_controls.sort_by_key(|(label, _, _)| {
        if label.starts_with("workspace-") {
            0
        } else {
            1
        }
    });
    assert!(
        !sidebar_controls.is_empty(),
        "expected at least one hittable interactive control in #sidebar before opening overlay"
    );

    // 2. Open the narrow overlay (at 320×640, x=16..312 overlaps `#sidebar` at x=0..264).
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");
    window.draw();

    // 3. Dynamically find a point inside `inspector-pane`'s solid non-corner background
    //    (radius=16 excluded, nearest overlap center preferred) that:
    //    - overlaps a real `#sidebar` button behind it, and
    //    - does NOT lie on any interactive control inside `inspector-pane`.
    let (chosen_label, test_pt) = {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let pane = dom.by_id("inspector-pane").expect("inspector-pane");
        let pane_bounds = layout.nodes[pane.index()].bounds;

        let mut pane_controls = Vec::new();
        let mut stack = vec![pane];
        while let Some(cur) = stack.pop() {
            let d = dom.get(cur).expect("pane descendant");
            let id = d.stable_id().unwrap_or("");
            let is_interactive = matches!(d.role(), surface::Role::Button | surface::Role::Tab)
                || id == "ask-own"
                || id == "inspector-session-name"
                || id.starts_with("ask-option-")
                || id.starts_with("ask-row-");
            if is_interactive {
                pane_controls.push(layout.nodes[cur.index()].bounds);
            }
            stack.extend(dom.children(cur));
        }

        let in_rect = |x: f32, y: f32, r: surface::Rect| {
            x >= r.x && x <= r.x + r.width && y >= r.y && y <= r.y + r.height
        };

        let mut best: Option<(String, (f32, f32), f32, usize)> = None;
        for (label, _, sb) in &sidebar_controls {
            let priority = if label.starts_with("workspace-") {
                0
            } else {
                1
            };
            let x0 = sb.x.max(pane_bounds.x) + 2.;
            let x1 = (sb.x + sb.width).min(pane_bounds.x + pane_bounds.width) - 2.;
            let y0 = sb.y.max(pane_bounds.y) + 2.;
            let y1 = (sb.y + sb.height).min(pane_bounds.y + pane_bounds.height) - 2.;
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let steps = 12;
            for iy in 0..=steps {
                let py = y0 + (y1 - y0) * (iy as f32 / steps as f32);
                for ix in 0..=steps {
                    let px = x0 + (x1 - x0) * (ix as f32 / steps as f32);
                    // Must sit inside the opaque rounded pane background (not transparent corner).
                    if !in_solid_rounded_rect(px, py, pane_bounds, 16.) {
                        continue;
                    }
                    if pane_controls.iter().any(|r| in_rect(px, py, *r)) {
                        continue;
                    }
                    let dist = (px - cx).hypot(py - cy);
                    let better = match &best {
                        None => true,
                        Some((_, _, best_dist, best_pri)) => {
                            (priority, dist.to_bits()) < (*best_pri, best_dist.to_bits())
                        }
                    };
                    if better {
                        best = Some((label.clone(), (px, py), dist, priority));
                    }
                }
            }
        }
        best.map(|(l, pt, _, _)| (l, pt)).unwrap_or_else(|| {
            panic!(
                "expected a solid non-corner overlap point between inspector-pane ({pane_bounds:?}, radius=16) and a #sidebar control ({sidebar_controls:?})"
            )
        })
    };

    // 4. Verify the closed-overlay positive control hits `#sidebar` at this exact point.
    window.press("inspector-close-btn");
    window.gone("inspector-pane");
    window.draw();
    {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let sidebar = dom.by_id("sidebar").expect("sidebar");
        let hit = layout.hit_test(dom, test_pt.0, test_pt.1);
        assert!(
            hit.is_some_and(|h| is_same_or_descendant(dom, h, sidebar)),
            "positive control failed before open: ({:.1},{:.1}) should hit #sidebar control {chosen_label:?}, got {hit:?}",
            test_pt.0,
            test_pt.1
        );
    }

    // 5. Reopen overlay and verify BOTH hit_test AND real pointer down/up do not leak to `#sidebar`.
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");
    window.draw();
    {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let sidebar = dom.by_id("sidebar").expect("sidebar");
        let hit = layout.hit_test(dom, test_pt.0, test_pt.1);
        let hit_desc = hit.map(|h| {
            let hd = dom.get(h).expect("hit node");
            format!(
                "{h:?} id={} name={:?} role={:?}",
                hd.stable_id().unwrap_or("-"),
                hd.name(),
                hd.role()
            )
        });
        assert!(
            hit.is_none_or(|h| !is_same_or_descendant(dom, h, sidebar)),
            "narrow overlay solid background at ({:.1},{:.1}) leaked hit to #sidebar control {chosen_label:?}: hit={hit_desc:?}",
            test_pt.0,
            test_pt.1
        );
    }

    let ws_before = window.rpc("workspace.list", json!({}))["workspaces"].clone();
    window
        .runtime
        .dispatch(Event::PointerDown {
            x: test_pt.0,
            y: test_pt.1,
        })
        .expect("pointer down");
    window
        .runtime
        .dispatch(Event::PointerUp {
            x: test_pt.0,
            y: test_pt.1,
        })
        .expect("pointer up");
    window.draw();

    assert!(
        !window.has("app-settings-dialog"),
        "clicking narrow overlay solid background at ({:.1},{:.1}) opened settings!",
        test_pt.0,
        test_pt.1
    );
    assert!(
        !window.has("workspace-dialog"),
        "clicking narrow overlay solid background at ({:.1},{:.1}) opened workspace dialog!",
        test_pt.0,
        test_pt.1
    );
    assert_eq!(
        window.rpc("workspace.list", json!({}))["workspaces"],
        ws_before,
        "clicking narrow overlay solid background must not switch/change workspaces"
    );
    assert!(
        window.has("inspector-pane") && window.has("ask-panel"),
        "overlay and waiting question must stay intact"
    );
    assert!(
        asked.try_wait().unwrap().is_none(),
        "question must remain unanswered"
    );
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn narrow_overlay_native_pointer_clicks_shield_background_and_reach_controls() {
    let size = (320., 640.);
    let mut window = RealFontWindow::open(size);
    let caller = window.first_caller();
    let asked = caller.ask(&question(
        "NativePtr",
        "Native pointer works?",
        &["Ship", "Hold"],
    ));
    window.shows("inspector-waiting-dot");

    let native_click = |window: &mut RealFontWindow, x: f32, y: f32| {
        for phase in [
            surface_app::PointerPhase::Down,
            surface_app::PointerPhase::Up,
        ] {
            window
                .runtime
                .dispatch_pointer_input(surface_app::PointerInput {
                    phase,
                    button: Some(surface_app::PointerButton::Primary),
                    position: (x, y),
                    bounds: surface::Rect::default(),
                    modifiers: Modifiers::default(),
                    click_count: u8::from(phase == surface_app::PointerPhase::Down),
                })
                .expect("pointer");
        }
        window.draw();
    };

    let center_of = |window: &RealFontWindow, id: &str| {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
        let b = layout.nodes[node.index()].bounds;
        (b.x + b.width * 0.5, b.y + b.height * 0.5)
    };

    let in_solid_rounded_rect = |x: f32, y: f32, r: surface::Rect, radius: f32| {
        if x < r.x || x > r.x + r.width || y < r.y || y > r.y + r.height {
            return false;
        }
        let left_cx = r.x + radius;
        let right_cx = r.x + r.width - radius;
        let top_cy = r.y + radius;
        let bot_cy = r.y + r.height - radius;
        if x < left_cx && y < top_cy {
            (x - left_cx).hypot(y - top_cy) <= radius
        } else if x > right_cx && y < top_cy {
            (x - right_cx).hypot(y - top_cy) <= radius
        } else if x < left_cx && y > bot_cy {
            (x - left_cx).hypot(y - bot_cy) <= radius
        } else if x > right_cx && y > bot_cy {
            (x - right_cx).hypot(y - bot_cy) <= radius
        } else {
            true
        }
    };

    // Open overlay and let the 220ms entry guard expire.
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");
    window.serve_for(Duration::from_millis(260));
    window.draw();

    // 1. Native click on solid non-corner overlay background overlapping `#sidebar` must not leak.
    let bg_pt = {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let pane = dom.by_id("inspector-pane").expect("inspector-pane");
        let pane_bounds = layout.nodes[pane.index()].bounds;
        let sidebar = dom.by_id("sidebar").expect("sidebar");
        let mut sidebar_buttons = Vec::new();
        let mut stack = vec![sidebar];
        while let Some(cur) = stack.pop() {
            let d = dom.get(cur).expect("sidebar descendant");
            if d.role() == surface::Role::Button {
                let b = layout.nodes[cur.index()].bounds;
                if b.width > 4. && b.height > 4. {
                    sidebar_buttons.push(b);
                }
            }
            stack.extend(dom.children(cur));
        }
        let mut pane_controls = Vec::new();
        let mut pstack = vec![pane];
        while let Some(cur) = pstack.pop() {
            let d = dom.get(cur).expect("pane descendant");
            let id = d.stable_id().unwrap_or("");
            if matches!(d.role(), surface::Role::Button | surface::Role::Tab)
                || id == "ask-own"
                || id == "inspector-session-name"
                || id.starts_with("ask-option-")
                || id.starts_with("ask-row-")
            {
                pane_controls.push(layout.nodes[cur.index()].bounds);
            }
            pstack.extend(dom.children(cur));
        }
        let in_rect = |x: f32, y: f32, r: surface::Rect| {
            x >= r.x && x <= r.x + r.width && y >= r.y && y <= r.y + r.height
        };
        let mut picked = None;
        'search: for sb in &sidebar_buttons {
            let x0 = sb.x.max(pane_bounds.x) + 2.;
            let x1 = (sb.x + sb.width).min(pane_bounds.x + pane_bounds.width) - 2.;
            let y0 = sb.y.max(pane_bounds.y) + 2.;
            let y1 = (sb.y + sb.height).min(pane_bounds.y + pane_bounds.height) - 2.;
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            for iy in 0..=12 {
                let py = y0 + (y1 - y0) * (iy as f32 / 12.);
                for ix in 0..=12 {
                    let px = x0 + (x1 - x0) * (ix as f32 / 12.);
                    if in_solid_rounded_rect(px, py, pane_bounds, 16.)
                        && !pane_controls.iter().any(|r| in_rect(px, py, *r))
                    {
                        picked = Some((px, py));
                        break 'search;
                    }
                }
            }
        }
        picked.expect("solid background overlap point")
    };
    let ws_before = window.rpc("workspace.list", json!({}))["workspaces"].clone();
    native_click(&mut window, bg_pt.0, bg_pt.1);
    assert!(!window.has("app-settings-dialog"));
    assert!(!window.has("workspace-dialog"));
    assert_eq!(
        window.rpc("workspace.list", json!({}))["workspaces"],
        ws_before
    );
    assert!(window.has("inspector-pane") && window.has("ask-panel"));

    // 2. Native click on `inspector-close-btn` must close the overlay (not be swallowed by wrapper).
    let (close_x, close_y) = center_of(&window, "inspector-close-btn");
    native_click(&mut window, close_x, close_y);
    assert!(
        !window.has("inspector-pane"),
        "native click on inspector-close-btn ({close_x:.1},{close_y:.1}) must close overlay"
    );

    // 3. Reopen and verify native click on `inspector-return-btn` closes the overlay.
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("inspector-return-btn");
    window.serve_for(Duration::from_millis(260));
    window.draw();
    let (ret_x, ret_y) = center_of(&window, "inspector-return-btn");
    native_click(&mut window, ret_x, ret_y);
    assert!(
        !window.has("inspector-pane"),
        "native click on inspector-return-btn ({ret_x:.1},{ret_y:.1}) must close overlay"
    );

    // 4. Reopen and answer via native clicks on `ask-option-0` and `ask-send` (no `activate`).
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");
    window.serve_for(Duration::from_millis(260));
    window.draw();
    let (opt_x, opt_y) = center_of(&window, "ask-option-0");
    native_click(&mut window, opt_x, opt_y);
    let (send_x, send_y) = center_of(&window, "ask-send");
    native_click(&mut window, send_x, send_y);
    assert_eq!(
        window.answer_of(asked)["answers"][0]["chosen"],
        json!(["Ship"]),
        "native clicks on ask-option-0 and ask-send must submit the answer"
    );
}

fn find_ask_scroll(dom: &surface::MicroDom, panel_node: surface::NodeId) -> surface::NodeId {
    let mut stack = vec![panel_node];
    while let Some(cur) = stack.pop() {
        let d = dom.get(cur).expect("panel descendant");
        if d.stable_id()
            .is_some_and(|id| id.starts_with("ask-scroll-"))
            || d.name() == "The question and its answers"
        {
            return cur;
        }
        stack.extend(dom.children(cur));
    }
    panic!("no ask-scroll node inside ask-panel");
}

fn effective_clip(
    dom: &surface::MicroDom,
    layout: &surface::ComputedDom,
    size: (f32, f32),
    node: surface::NodeId,
) -> (f32, f32, f32, f32) {
    let (mut left, mut top, mut right, mut bottom) = (0.0_f32, 0.0_f32, size.0, size.1);
    let mut cur = dom.get(node).expect("node").parent();
    while let Some(anc) = cur {
        let data = dom.get(anc).expect("ancestor");
        if data.style().clip {
            let b = layout.nodes[anc.index()].bounds;
            left = left.max(b.x);
            top = top.max(b.y);
            right = right.min(b.x + b.width);
            bottom = bottom.min(b.y + b.height);
        }
        cur = data.parent();
    }
    (left, top, right, bottom)
}

fn assert_in_clip(
    window: &RealFontWindow,
    size: (f32, f32),
    label: &str,
    node: surface::NodeId,
) -> surface::Rect {
    let dom = window.runtime.dom();
    let layout = window.runtime.computed().expect("layout");
    let at = layout.nodes[node.index()].bounds;
    let (cl, ct, cr, cb) = effective_clip(dom, layout, size, node);
    assert!(
        at.width > 0.
            && at.height > 0.
            && at.x >= cl - 0.5
            && at.x + at.width <= cr + 0.5
            && at.y >= ct - 0.5
            && at.y + at.height <= cb + 0.5,
        "{size:?}: {label} {at:?} clipped outside ({cl:.1},{ct:.1})..({cr:.1},{cb:.1})"
    );
    at
}

fn scroll_inspector(window: &mut RealFontWindow, delta_y: f32) {
    window.draw();
    let dom = window.runtime.dom();
    let layout = window.runtime.computed().expect("layout");
    let node = dom.by_id("inspector-scroll").expect("inspector-scroll");
    let b = layout.nodes[node.index()].bounds;
    window
        .runtime
        .dispatch(Event::Scroll {
            x: b.x + b.width * 0.5,
            y: b.y + b.height * 0.5,
            delta_x: 0.,
            delta_y,
        })
        .expect("scroll inspector");
    window.draw();
}

fn designate_console_real(window: &mut RealFontWindow, tab_index: usize) {
    let orig = window.size;
    window.size = (1280., orig.1);
    window.runtime.set_viewport(1280., orig.1).expect("widen");
    window.draw();
    let id = format!("session-{tab_index}");
    let node = window
        .runtime
        .dom()
        .by_id(&id)
        .unwrap_or_else(|| panic!("no tab node {id}"));
    let bounds = window.runtime.computed().expect("layout").nodes[node.index()].bounds;
    window
        .runtime
        .dispatch(Event::SecondaryDown {
            x: bounds.x + bounds.width * 0.5,
            y: bounds.y + bounds.height * 0.5,
        })
        .expect("right click tab");
    window.draw();
    window.draw();
    window.shows("tab-menu-console");
    window
        .runtime
        .activate("tab-menu-console")
        .expect("console");
    window.draw();
    window.size = orig;
    window
        .runtime
        .set_viewport(orig.0, orig.1)
        .expect("restore");
    window.draw();
}

fn assert_short_multi_question_long_title(with_status: bool) {
    let size = (320., 540.);
    let script = with_status.then_some(
        "printf '\\033]7501;state=working:app=claude-code:msg=V2FpdGluZyBvbiBzdGFnaW5nIGRlcGxveQ==\\033\\\\'; read a",
    );
    let mut window = RealFontWindow::open_with_script(size, script);
    let first = window.first_caller();
    if with_status {
        window
            .runtime
            .activate("inspector-toggle-btn")
            .expect("open inspector");
        window.draw();
        window.shows("inspector-status");
        window.shows("inspector-section-processes");
        window
            .runtime
            .activate("inspector-close-btn")
            .expect("close");
        window.draw();
    }

    // Open a tab with a name long enough to wrap `ask-title` to at least 4 lines at 320px,
    // and designate the other tab as the workspace console so `ask-forward` is also mounted.
    let long_name = "release-coordinator-staging-deployment-verification-worker-alpha";
    let opened = window.rpc(
        "tab.open",
        json!({ "session_name": long_name, "focus": true }),
    );
    let worker = Caller {
        socket: window.socket.clone(),
        session: opened["session_id"].as_u64().expect("session_id"),
        profile: window.rpc("tab.status", json!({ "session_id": opened["session_id"] }))
            ["profile_id"]
            .as_str()
            .expect("profile_id")
            .to_owned(),
    };
    let _ = first;
    designate_console_real(&mut window, 0);
    let target = worker;

    let body = json!({
        "questions": [
            {
                "name": "Target",
                "question": "Which target should receive this release?",
                "options": [
                    { "label": "Staging cluster", "description": "Run smoke tests first" },
                    { "label": "Canary region", "description": "Send five percent traffic" },
                    { "label": "Hold release", "description": "Wait for morning review" }
                ]
            },
            {
                "name": "Rollback",
                "question": "How should rollback run if checks fail?",
                "options": [
                    { "label": "Automatic", "description": "Revert immediately" },
                    { "label": "Manual", "description": "Pause for operator" }
                ]
            },
            {
                "name": "Notice",
                "question": "Where should the summary be posted?",
                "options": [
                    { "label": "Release thread", "description": "Keep in one thread" },
                    { "label": "No notice", "description": "Skip posting" }
                ]
            }
        ]
    });
    let mut asked = target.ask(&body);
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");
    window.shows("ask-source");
    window.shows("ask-first");
    if with_status {
        window.shows("inspector-status");
        window.shows("inspector-status-detail");
        window.shows("inspector-section-processes");
    } else {
        assert!(
            !window.has("inspector-status-detail"),
            "expected no status detail line on shell tab"
        );
        assert!(
            !window.has("inspector-section-processes"),
            "expected no Processes section on shell tab"
        );
    }
    window.draw();

    // Verify `ask-source` actually wraps to at least 4 lines.
    {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let title = dom.by_id("ask-source").expect("ask-source");
        let title_b = layout.nodes[title.index()].bounds;
        assert!(
            title_b.height >= 55.,
            "with_status={with_status}: expected 4-line ask-source, got {title_b:?}"
        );
    }

    // Verify `ask-scroll` keeps enough room for the prompt, hint, and first option,
    // and that scrolling the outer column reaches the prompt at the top and every
    // option, button, and folded section header below.
    {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let panel = dom.by_id("ask-panel").expect("ask-panel");
        let scroll = find_ask_scroll(dom, panel);
        let scroll_b = layout.nodes[scroll.index()].bounds;
        let q = dom.by_id("ask-question").expect("ask-question");
        let q_b = layout.nodes[q.index()].bounds;
        let opt0 = dom.by_id("ask-option-0").expect("ask-option-0");
        let opt0_b = layout.nodes[opt0.index()].bounds;
        let needed = (opt0_b.y + opt0_b.height) - q_b.y;
        assert!(
            scroll_b.height + 0.5 >= needed,
            "with_status={with_status}: ask-scroll too short ({:.1} px) for prompt+option0 ({needed:.1} px): scroll={scroll_b:?} q={q_b:?} opt0={opt0_b:?}",
            scroll_b.height
        );
    }

    // Scroll back to top of inspector and verify the header and prompt are reachable.
    scroll_inspector(&mut window, -2000.);
    {
        let dom = window.runtime.dom();
        let title = dom.by_id("ask-source").expect("ask-source");
        assert_in_clip(&window, size, "ask-source", title);
    }
    // Check prompt and first option are each reachable in the outer clip.
    {
        let dom = window.runtime.dom();
        let q = dom.by_id("ask-question").expect("ask-question");
        let opt0 = dom.by_id("ask-option-0").expect("ask-option-0");
        let layout = window.runtime.computed().expect("layout");
        let panel = dom.by_id("ask-panel").expect("ask-panel");
        let scroll = find_ask_scroll(dom, panel);
        let scroll_b = layout.nodes[scroll.index()].bounds;
        let q_b = layout.nodes[q.index()].bounds;
        let opt0_b = layout.nodes[opt0.index()].bounds;
        assert!(
            q_b.y >= scroll_b.y - 0.5 && opt0_b.y + opt0_b.height <= scroll_b.y + scroll_b.height + 0.5,
            "with_status={with_status}: prompt and option0 must both fit inside ask-scroll: scroll={scroll_b:?} q={q_b:?} opt0={opt0_b:?}"
        );
    }

    // Keyboard focus brings each option into view through BOTH inner and outer scrollers.
    for (digit, opt_id) in [
        ("1", "ask-option-0"),
        ("2", "ask-option-1"),
        ("3", "ask-option-2"),
    ] {
        window.key(Key::Character(digit.into()), Modifiers::default());
        assert_eq!(window.focused().as_deref(), Some(opt_id));
        let dom = window.runtime.dom();
        let opt = dom.by_id(opt_id).expect(opt_id);
        assert_in_clip(&window, size, opt_id, opt);
    }

    // Scrolling the outer column reaches the buttons and every folded section below.
    scroll_inspector(&mut window, 2000.);
    let mut below_ids = vec!["inspector-section-overview", "inspector-section-messages"];
    if with_status {
        below_ids.push("inspector-section-processes");
    }
    for id in ["ask-first", "ask-own"].into_iter().chain(below_ids) {
        let dom = window.runtime.dom();
        let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
        assert_in_clip(&window, size, id, node);
    }

    // Verify step 2 (adds Back button) keeps room for its prompt and first option too.
    scroll_inspector(&mut window, -2000.);
    window.key(Key::ArrowRight, Modifiers::default());
    window.shows("ask-back");
    window.draw();
    {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let panel = dom.by_id("ask-panel").expect("ask-panel");
        let scroll = find_ask_scroll(dom, panel);
        let scroll_b = layout.nodes[scroll.index()].bounds;
        let q = dom.by_id("ask-question").expect("ask-question");
        let q_b = layout.nodes[q.index()].bounds;
        let opt0 = dom.by_id("ask-option-0").expect("ask-option-0");
        let opt0_b = layout.nodes[opt0.index()].bounds;
        let needed = (opt0_b.y + opt0_b.height) - q_b.y;
        assert!(
            scroll_b.height + 0.5 >= needed,
            "with_status={with_status} step2: ask-scroll too short ({:.1} px) for prompt+option0 ({needed:.1} px)",
            scroll_b.height
        );
    }
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn short_overlay_320x540_multi_question_long_title_without_status() {
    assert_short_multi_question_long_title(false);
}

#[test]
fn short_overlay_320x540_multi_question_long_title_with_status() {
    assert_short_multi_question_long_title(true);
}

#[test]
fn wide_window_1280x800_keeps_folded_headers_pinned_without_outer_scroll() {
    let size = (1280., 800.);
    let mut window = RealFontWindow::open(size);
    let caller = window.first_caller();
    let body = json!({
        "questions": [{
            "name": "WideCheck",
            "question": "Choose the deployment plan for the wide window test.",
            "options": [
                { "label": "Plan A", "description": "First long option description to ensure the question body scrolls internally on desktop sizes." },
                { "label": "Plan B", "description": "Second long option description to ensure the question body scrolls internally on desktop sizes." },
                { "label": "Plan C", "description": "Third long option description to ensure the question body scrolls internally on desktop sizes." },
                { "label": "Plan D", "description": "Fourth long option description to ensure the question body scrolls internally on desktop sizes." }
            ]
        }]
    });
    let mut asked = caller.ask(&body);
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");
    window.draw();

    {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let outer = dom.by_id("inspector-scroll").expect("inspector-scroll");
        let outer_b = layout.nodes[outer.index()].bounds;
        let extent = surface::scroll_extent(dom, layout, outer).expect("scroll extent");
        assert!(
            extent.1 <= outer_b.height + 0.5,
            "wide window must not scroll outer column: extent={extent:?} bounds={outer_b:?}"
        );
        for id in [
            "ask-question",
            "ask-first",
            "ask-own",
            "ask-send",
            "inspector-section-overview",
            "inspector-section-messages",
        ] {
            let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
            assert_in_clip(&window, size, id, node);
        }
    }

    // Focusing option 4 scrolls inner `ask-scroll` without moving folded headers.
    window.key(Key::Character("4".into()), Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-3"));
    let dom = window.runtime.dom();
    let opt3 = dom.by_id("ask-option-3").expect("ask-option-3");
    assert_in_clip(&window, size, "ask-option-3", opt3);
    let overview = dom
        .by_id("inspector-section-overview")
        .expect("inspector-section-overview");
    assert_in_clip(&window, size, "inspector-section-overview", overview);
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn jump_to_review_step_at_320x540_keeps_send_button_visible_immediately() {
    let size = (320., 540.);
    let mut window = RealFontWindow::open(size);
    let first = window.first_caller();
    let long_name = "release-coordinator-staging-deployment-verification-worker-alpha";
    let opened = window.rpc(
        "tab.open",
        json!({ "session_name": long_name, "focus": true }),
    );
    let worker = Caller {
        socket: window.socket.clone(),
        session: opened["session_id"].as_u64().expect("session_id"),
        profile: window.rpc("tab.status", json!({ "session_id": opened["session_id"] }))
            ["profile_id"]
            .as_str()
            .expect("profile_id")
            .to_owned(),
    };
    let _ = first;
    designate_console_real(&mut window, 0);

    let body = json!({
        "questions": [
            {
                "name": "Target",
                "question": "Which target should receive this release?",
                "options": [
                    { "label": "Staging cluster with extended smoke verification checks", "description": "Run smoke tests first" },
                    { "label": "Canary region", "description": "Send five percent traffic" }
                ]
            },
            {
                "name": "Rollback",
                "question": "How should rollback run if checks fail?",
                "options": [
                    { "label": "Automatic", "description": "Revert immediately" },
                    { "label": "Manual", "description": "Pause for operator" }
                ]
            },
            {
                "name": "Notice",
                "question": "Where should the summary be posted?",
                "options": [
                    { "label": "Release thread", "description": "Keep in one thread" },
                    { "label": "No notice", "description": "Skip posting" }
                ]
            }
        ]
    });
    let mut asked = worker.ask(&body);
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), meta());
    window.shows("inspector-pane");
    window.shows("ask-panel");
    window.shows("ask-source");

    // Advance through all three questions to reach the review step (`ask-row-0` + `Send answers`).
    for _ in 0..3 {
        window.serve_for(Duration::from_millis(260));
        window.runtime.activate("ask-option-0").expect("pick opt 0");
        window.draw();
    }
    window.shows("ask-row-0");
    window.shows("ask-send");
    assert_eq!(window.focused().as_deref(), Some("ask-send"));
    {
        let dom = window.runtime.dom();
        let layout = window.runtime.computed().expect("layout");
        let title_b = layout.nodes[dom.by_id("ask-source").expect("ask-source").index()].bounds;
        assert!(
            title_b.height >= 55.,
            "expected 4-line ask-source, got {title_b:?}"
        );
    }

    // Way 1: close overlay, jump back with Cmd+J, check immediately before any other key/wheel.
    window
        .runtime
        .activate("inspector-close-btn")
        .expect("close overlay");
    window.gone("inspector-pane");
    window.key(Key::Character("j".into()), meta());
    window.shows("ask-send");
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-send"),
        "Cmd+J must focus ask-send on review step"
    );
    {
        let dom = window.runtime.dom();
        let send = dom.by_id("ask-send").expect("ask-send");
        assert_in_clip(&window, size, "ask-send after Cmd+J", send);
    }

    // Way 2: switch to origin worker tab, press `Go to console`, check immediately before any other key/wheel.
    window.rpc("tab.focus", json!({ "session_id": worker.session }));
    window.draw();
    if !window.has("inspector-pane") {
        window
            .runtime
            .activate("inspector-toggle-btn")
            .expect("open inspector on worker");
        window.draw();
    }
    window.shows("ask-go-console");
    window
        .runtime
        .activate("ask-go-console")
        .expect("go to console");
    window.draw();
    window.shows("ask-send");
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-send"),
        "Go to console must focus ask-send on review step"
    );
    {
        let dom = window.runtime.dom();
        let send = dom.by_id("ask-send").expect("ask-send");
        assert_in_clip(&window, size, "ask-send after Go to console", send);
    }

    let _ = asked.kill();
    let _ = asked.wait();
}
