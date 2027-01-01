//! End-to-end tests for workspace console question forwarding (#499).

#[path = "support/home.rs"]
mod home;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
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

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn socket_path(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(format!(
        "/tmp/rt-askfwd-{label}-{}-{n}.sock",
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

#[derive(Default)]
struct Spy(std::sync::Mutex<Vec<rusterm::notify::Notification>>);

impl rusterm::notify::Notifier for Spy {
    fn send(&self, notification: &rusterm::notify::Notification) {
        self.0.lock().expect("spy").push(notification.clone());
    }
}

impl Window {
    fn open() -> Self {
        Self::open_with(socket_path("no-daemon"), None, Arc::new(NoopNotifier))
    }

    fn on(daemon: PathBuf) -> Self {
        Self::open_with(daemon, None, Arc::new(NoopNotifier))
    }

    fn open_with(
        daemon: PathBuf,
        store: Option<PathBuf>,
        notifier: Arc<dyn rusterm::notify::Notifier>,
    ) -> Self {
        let socket = socket_path("window");
        let for_app = socket.clone();
        let clipboard = Clipboard::memory();
        let harness = Harness::open(1200., 800., move |wake| {
            rusterm::sign_in_env_of_the_next_window(vec![], Duration::from_secs(1));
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
                store.clone(),
                Arc::clone(&notifier),
                daemon.clone(),
                Some(for_app.clone()),
            )
        });
        Self { harness, socket }
    }

    fn try_rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let socket = self.socket.clone();
        let name = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(send_request(&socket, &name, params)));
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(result) = rx.try_recv() {
                return result;
            }
            assert!(Instant::now() < deadline, "no answer to {method}");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.try_rpc(method, params)
            .unwrap_or_else(|why| panic!("{method}: {why}"))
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

    fn open_workspace(&mut self, name: &str) -> Caller {
        let created = self.rpc(
            "workspace.create",
            json!({ "folder": "/tmp", "name": name, "select": false }),
        );
        let session = created["session_id"]
            .as_u64()
            .expect("workspace session_id");
        let status = self.rpc("tab.status", json!({ "session_id": session }));
        Caller {
            socket: self.socket.clone(),
            session,
            profile: status["profile_id"].as_str().expect("profile").to_owned(),
            tab_id: status["tab_id"].as_str().expect("tab_id").to_owned(),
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

    fn status(&mut self, caller: &Caller) -> String {
        self.rpc("tab.status", json!({ "session_id": caller.session }))["status"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn has(&self, id: &str) -> bool {
        self.harness.runtime().dom().by_id(id).is_some()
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

    /// Explicitly opens the Tab Inspector (docked if wide, overlay if narrow),
    /// waits for the Questions page tab to mount, and selects it. Never called
    /// implicitly by wait helpers.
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

    fn gone(&mut self, id: &str) {
        self.until(&format!("{id} stays"), |w| !w.has(id));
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
    fn environment(&self, command: &mut Command) {
        command
            .env("RUSTERM_SOCKET", &self.socket)
            .env("RUSTERM_SESSION_ID", self.session.to_string())
            .env("RUSTERM_PROFILE_ID", &self.profile);
    }

    fn ask(&self, args: &[&str], question: &Value) -> Child {
        let mut cmd = Command::new(BIN);
        cmd.alone();
        self.environment(&mut cmd);
        start(cmd.arg("ask").args(args), &question.to_string())
    }

    fn mcp(&self) -> Child {
        let mut cmd = Command::new(BIN);
        cmd.alone();
        self.environment(&mut cmd);
        cmd.arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("mcp starts")
    }
}

fn start(cmd: &mut Command, input: &str) -> Child {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rusterm starts");
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child
}

fn question(name: &str, text: &str, labels: &[&str]) -> Value {
    json!({
        "name": name,
        "question": text,
        "options": labels.iter().map(|l| json!({"label": l, "description": format!("About {l}.")})).collect::<Vec<_>>(),
    })
}

fn call(qs: &[Value]) -> Value {
    json!({ "questions": qs })
}

fn cmd_j() -> Modifiers {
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

#[test]
fn cli_auto_routes_to_workspace_console_and_returns_exact_once_without_pty_input() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);

    // Designate tab 0 as workspace console via tab context menu (plain language, no UUID/tab_id).
    window.open_tab_menu(0);
    window.shows("tab-menu-console");
    window.press("tab-menu-console");
    assert!(
        !window.texts().contains(&console.tab_id),
        "UI must not leak tab_id"
    );

    // Rename the console tab; designation persists via stable tab_id.
    window.rpc(
        "tab.rename",
        json!({ "session_id": console.session, "session_name": "ops-console" }),
    );

    let worker_screen_before = window.screen(&worker);
    let console_screen_before = window.screen(&console);
    let asked = worker.ask(
        &[],
        &call(&[question("Auth", "Pick sign-in?", &["Passkey", "Email"])]),
    );

    // Console shows waiting dot passively until Questions is opened; no re-forward button.
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.shows("ask-queue-count");
    window.shows("ask-source");
    assert!(
        !window.has("ask-forward"),
        "console must not show re-forward"
    );
    let texts = window.texts();
    assert!(texts.contains("Pending 1 / 1"), "{texts}");
    assert!(texts.contains("auth-worker"), "{texts}");
    assert_eq!(window.status(&console), "waiting");

    // Worker tab shows compact read-only waiting strip and zero option controls.
    window.focus_tab(&worker);
    window.open_questions();
    window.shows("ask-forwarded");
    assert!(
        !window.has("ask-option-0"),
        "origin must not have answering controls"
    );
    window.press("ask-go-console");
    window.shows("ask-option-0");

    // Answer in console -> original worker CLI receives exact JSON once.
    window.press("ask-option-1");
    window.press("ask-send");
    let answer = window.answer_of(asked);
    assert_eq!(
        answer,
        json!({"result": "answered", "answers": [{"name": "Auth", "chosen": ["Email"], "own": null}]})
    );
    assert_eq!(window.screen(&worker), worker_screen_before);
    assert_eq!(window.screen(&console), console_screen_before);
}

#[test]
fn multi_source_queue_and_dismiss_one_leave_other_sources_intact() {
    let mut window = Window::open();
    let _console = window.first_caller();
    let w1 = window.open_tab(Some("auth-worker"), false);
    let w2 = window.open_tab(Some("billing-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let q1 = w1.ask(
        &[],
        &call(&[question("Login", "Auth method?", &["Google", "Email"])]),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("q1", |w| w.texts().contains("Auth method?"));
    let q2 = w2.ask(
        &[],
        &call(&[question("Bill", "Invoice format?", &["PDF", "CSV"])]),
    );
    window.until("q2 queued", |w| w.texts().contains("Pending 1 / 2"));
    assert!(window.has("ask-queue-next"));
    assert!(window.texts().contains("billing-worker"));

    // Closing the active question asks first, then sends stopped ONLY to w1 and leaves w2 intact.
    window.press("ask-close");
    window.press("ask-stop-confirm");
    assert_eq!(
        window.answer_of(q1),
        json!({
            "result": "not_answered",
            "reason": "stopped",
            "next": "The user closed the question and wants you to stop. Do not decide by yourself, do not go on with other work, do not ask the question again (not even in plain text), and do not list or offer the options again. Reply with one short sentence saying you stopped and are waiting for the next message, then end your turn."
        })
    );
    window.until("q2 promoted", |w| w.texts().contains("Invoice format?"));
    assert!(window.texts().contains("Pending 1 / 1"));
    window.press("ask-option-1");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(q2),
        json!({"result": "answered", "answers": [{"name": "Bill", "chosen": ["CSV"], "own": null}]})
    );
}

#[test]
fn no_console_fallback_then_manual_forward_preserves_custom_text_and_esc_cancel() {
    let mut window = Window::open();
    let worker = window.first_caller();
    let other = window.open_tab(Some("ops-console"), false);

    // No console designated and name is not `console` -> stays local with no forward button.
    let asked = worker.ask(
        &[],
        &call(&[question("Scope", "Which scope?", &["Core", "All"])]),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    assert!(!window.has("ask-forward"));
    window.write_own("keep-my-draft");

    // Designate tab 1 as workspace console via tab menu.
    window.open_tab_menu(1);
    window.press("tab-menu-console");

    // Back on worker: Forward to console button now appears.
    window.focus_tab(&worker);
    window.open_questions();
    window.shows("ask-forward");
    window.press("ask-forward");
    window.shows("ask-forward-confirm");
    window.key(Key::Escape, Modifiers::default());
    window.gone("ask-forward-confirm");
    assert!(
        window.texts().contains("keep-my-draft"),
        "Esc must keep draft"
    );

    // Confirm forward to console.
    window.press("ask-forward");
    window.press("ask-forward-confirm");
    window.shows("ask-forwarded");

    // Answer from console preserving custom text.
    window.focus_tab(&other);
    window.open_questions();
    window.shows("ask-panel");
    assert!(window.texts().contains("keep-my-draft"));
    window.press("ask-send");
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "answered", "answers": [{"name": "Scope", "chosen": [], "own": "keep-my-draft"}]})
    );
}

#[test]
fn console_close_returns_drafts_without_stealing_focus_from_another_open_tab() {
    let mut window = Window::open();
    let w1 = window.first_caller();
    let console = window.open_tab(Some("console"), false);
    let other_worker = window.open_tab(Some("other-worker"), false);

    // Default unique `<workspace>:console` routes w1 automatically.
    let asked = w1.ask(
        &[],
        &call(&[question("Sec", "Enable audit?", &["Yes", "No"])]),
    );
    window.focus_tab(&console);
    window.open_questions();
    window.shows("ask-panel");
    window.write_own("keep-on-close");

    // Switch to 3rd open tab (`other-worker`) and keep focus in its terminal.
    window.focus_tab(&other_worker);
    window.harness.draw();
    let other_worker_focus = window.focused();

    // Close the console tab while user works in `other-worker`.
    window.rpc(
        "tab.close",
        json!({ "session_id": console.session, "force": true }),
    );
    window.harness.draw();
    assert_eq!(
        window.focused(),
        other_worker_focus,
        "closing console must not steal focus from other-worker"
    );
    assert_eq!(
        window.rpc("tab.status", json!({ "session_id": other_worker.session }))["active"],
        json!(true),
        "other-worker must remain selected"
    );

    // w1 has its question, return notice, and custom text back.
    window.focus_tab(&w1);
    window.open_questions();
    window.shows("ask-returned");
    window.shows("ask-panel");
    assert!(window.texts().contains("keep-on-close"));
    window.press("ask-send");
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "answered", "answers": [{"name": "Sec", "chosen": [], "own": "keep-on-close"}]})
    );
}

#[test]
fn caller_cancel_locks_safe_notice_and_cmd_j_jumps_directly_to_next_queued_question() {
    let mut window = Window::open();
    let _console = window.first_caller();
    let w1 = window.open_tab(Some("auth-worker"), false);
    let w2 = window.open_tab(Some("billing-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let mut q1 = w1.ask(&[], &call(&[question("First", "First q?", &["A", "B"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("q1", |w| w.texts().contains("First q?"));
    let mut q2 = w2.ask(&[], &call(&[question("Second", "Second q?", &["C", "D"])]));
    window.until("q2", |w| w.texts().contains("Pending 1 / 2"));

    // Focus q1 in console, then kill caller w1.
    window.key(Key::Character("j".into()), cmd_j());
    q1.kill().unwrap();
    q1.wait().unwrap();
    window.shows("ask-notice");
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Even past the 500ms fresh guard, safe notice remains locked until ⌘J/Esc/dismiss.
    let_pass(&mut window, Duration::from_millis(600));
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_err(),
        "next queued question must remain locked under safe notice after 500ms"
    );

    // Tab, repeated Enter, Space must stay locked on ask-notice and never answer q2.
    window.key(Key::Tab, Modifiers::default());
    window.key(Key::Enter, Modifiers::default());
    window.key(Key::Enter, Modifiers::default());
    window.key(Key::Space, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    assert!(q2.try_wait().unwrap().is_none(), "q2 must stay unanswered");

    // ⌘J unlocks safe notice and jumps DIRECTLY to q2's option (never back to ask-notice).
    window.key(Key::Character("j".into()), cmd_j());
    let on = window.focused().unwrap_or_default();
    assert!(
        on.starts_with("ask-option-"),
        "expected option focus, got {on}"
    );
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q2)["answers"][0]["chosen"], json!(["C"]));
    window.shows("ask-answered");
    assert!(
        window.has("ask-notice"),
        "safe notice must remain visible alongside answered line"
    );
}

#[test]
fn closing_queued_source_b_does_not_lock_currently_shown_source_a() {
    let mut window = Window::open();
    let _console = window.first_caller();
    let wa = window.open_tab(Some("worker-a"), false);
    let wb = window.open_tab(Some("worker-b"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let qa = wa.ask(&[], &call(&[question("A", "Question A?", &["A1", "A2"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("qa shown", |w| w.texts().contains("Question A?"));
    let qb = wb.ask(&[], &call(&[question("B", "Question B?", &["B1", "B2"])]));
    window.until("qb queued", |w| w.texts().contains("Pending 1 / 2"));

    // Close queued source B while A is actively displayed in console.
    window.rpc(
        "tab.close",
        json!({ "session_id": wb.session, "force": true }),
    );
    assert_eq!(
        window.answer_of(qb),
        json!({ "result": "not_answered", "reason": "tab_closed" })
    );
    window.harness.draw();
    assert!(
        !window.has("ask-notice"),
        "closing queued source B must not show a cancellation notice locking A"
    );
    assert!(
        window.has("ask-option-0"),
        "source A must remain immediately interactive without Cmd+J"
    );
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(qa),
        json!({ "result": "answered", "answers": [{ "name": "A", "chosen": ["A1"], "own": null }] })
    );
}

#[test]
fn console_close_return_guards_500ms_then_answers_exact_once() {
    let mut window = Window::open();
    let wa = window.first_caller();
    let console = window.open_tab(Some("console"), false);

    let mut asked = wa.ask(&[], &call(&[question("Ret", "Return me?", &["Yes", "No"])]));
    window.focus_tab(&console);
    window.open_questions();
    window.shows("ask-panel");
    window.write_own("exact-once-draft");

    // Close console -> returns question & draft to wa without stealing focus or sending early.
    // The exact 500ms FRESH timer guard is tested deterministically in src/ask/window.rs.
    window.rpc(
        "tab.close",
        json!({ "session_id": console.session, "force": true }),
    );
    window.focus_tab(&wa);
    window.open_questions();
    window.shows("ask-returned");
    window.shows("ask-panel");
    assert!(
        window.texts().contains("exact-once-draft"),
        "returned question must preserve custom draft"
    );
    let focused_now = window.focused();
    assert!(
        focused_now.as_deref() != Some("ask-send")
            && focused_now.as_deref() != Some("ask-option-0"),
        "returning question must not steal focus into answering controls: {focused_now:?}"
    );
    assert!(
        asked.try_wait().unwrap().is_none(),
        "caller must still wait before user submits"
    );
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-send");
    let (code, out, err) = window.end_of(asked);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.lines().count(),
        1,
        "caller must receive exact-once reply: {out}"
    );
    let reply: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        reply,
        json!({ "result": "answered", "answers": [{ "name": "Ret", "chosen": [], "own": "exact-once-draft" }] })
    );
}

#[test]
fn explicit_to_rejects_non_console_and_cross_workspace_targets_and_mcp_supports_to() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    let other_ws_console = window.open_workspace("other");
    window.rpc(
        "tab.rename",
        json!({ "session_id": other_ws_console.session, "session_name": "console" }),
    );
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    // Explicit --to non-console tab in same workspace -> rejected immediately.
    let bad = console.ask(
        &["--to", "auth-worker"],
        &call(&[question("Q", "Pick?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(bad);
    assert_eq!(code, 1);
    assert!(err.contains("not this workspace's live console"), "{err}");

    // Explicit --to cross-workspace UUID -> rejected immediately.
    let cross = worker.ask(
        &["--to", &other_ws_console.tab_id],
        &call(&[question("Q", "Pick?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(cross);
    assert_eq!(code, 1);
    assert!(err.contains("not this workspace's live console"), "{err}");

    // MCP `rusterm_ask_user` with valid `to` routes to workspace console and returns once.
    let mut mcp = worker.mcp();
    let mut mcp_in = mcp.stdin.take().unwrap();
    let mcp_out = mcp.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(mcp_out).lines().map_while(Result::ok) {
            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                if val["id"] == 2 {
                    let _ = tx.send(val);
                    break;
                }
            }
        }
    });
    writeln!(
        mcp_in,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})
    )
    .unwrap();
    writeln!(
        mcp_in,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "rusterm_ask_user",
                "arguments": {
                    "to": console.tab_id,
                    "questions": [question("McpQ", "From MCP?", &["One", "Two"])]
                }
            }
        })
    )
    .unwrap();
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.press("ask-option-0");
    window.press("ask-send");
    let deadline = Instant::now() + LIMIT;
    let reply = loop {
        if let Ok(val) = rx.try_recv() {
            break val;
        }
        assert!(Instant::now() < deadline, "MCP did not reply");
        window.harness.take_wake(Duration::from_millis(10));
        window.harness.draw();
    };
    assert_eq!(reply["result"]["isError"], json!(false));
    let payload: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["answers"][0]["chosen"], json!(["One"]));
    drop(mcp_in);
    let _ = mcp.wait();
    let_pass(&mut window, Duration::from_millis(50));
}

#[test]
fn console_switch_migrates_forwarded_drafts_and_unset_returns_them() {
    let mut window = Window::open();
    let _console_a = window.first_caller();
    let console_b = window.open_tab(Some("console-b"), false);
    let worker = window.open_tab(Some("worker"), false);

    // Designate tab 0 (`console_a`) as console.
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let asked = worker.ask(
        &[],
        &call(&[question("Mig", "Migrate me?", &["Yes", "No"])]),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.write_own("migrated-draft");

    // Switch workspace console from tab 0 -> tab 1 (`console_b`).
    window.open_tab_menu(1);
    window.press("tab-menu-console");
    assert!(
        !window.has("ask-panel"),
        "console_a must no longer hold worker's question"
    );

    window.focus_tab(&console_b);
    window.open_questions();
    window.shows("ask-panel");
    assert!(window.texts().contains("migrated-draft"));

    // Unset console_b -> question and draft return atomically to worker.
    window.open_tab_menu(1);
    window.press("tab-menu-console");
    assert!(
        !window.has("ask-panel"),
        "console_b must no longer hold worker's question"
    );

    window.focus_tab(&worker);
    window.open_questions();
    window.shows("ask-returned");
    window.shows("ask-panel");
    assert!(window.texts().contains("migrated-draft"));
    window.press("ask-send");
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "answered", "answers": [{"name": "Mig", "chosen": [], "own": "migrated-draft"}]})
    );
}

#[test]
fn ambiguous_console_stays_local_and_console_self_ask_has_no_waiting_strip() {
    let mut window = Window::open();
    let worker = window.first_caller();
    let _c1 = window.open_tab(Some("console"), false);
    let c2 = window.open_tab(Some("console"), false);

    // Two live tabs named `console` with unset console_tab_id -> stays local without guessing.
    let local = worker.ask(
        &[],
        &call(&[question("Amb", "Stays local?", &["Yes", "No"])]),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    assert!(!window.has("ask-source"));
    assert!(!window.has("ask-forwarded"));

    // Explicit --to console is rejected cleanly while ambiguous.
    let bad = worker.ask(
        &["--to", "console"],
        &call(&[question("Amb2", "Bad?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(bad);
    assert_eq!(code, 1);
    assert!(err.contains("multiple tabs named 'console'"), "{err}");

    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(local);

    // Designate tab 2 (`c2`) as console, then console asks itself -> stays local directly.
    window.open_tab_menu(2);
    window.press("tab-menu-console");
    window.focus_tab(&c2);
    let self_q = c2.ask(&[], &call(&[question("Self", "Console own?", &["A", "B"])]));
    // Inspector is already open on Questions here, so the waiting dot is hidden.
    window.until("self_q shown", |w| {
        w.has("ask-panel") && w.texts().contains("Console own?")
    });
    assert!(!window.has("ask-source"));
    assert!(!window.has("ask-forwarded"));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(self_q)["answers"][0]["chosen"],
        json!(["A"])
    );
}

#[test]
fn claude_code_hook_auto_routes_to_workspace_console() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let hook_input = json!({
        "tool_name": "AskUserQuestion",
        "tool_input": {
            "questions": [{
                "question": "Hook question?",
                "header": "Hook",
                "multiSelect": false,
                "options": [
                    {"label": "Alpha", "description": "First"},
                    {"label": "Beta", "description": "Second"}
                ]
            }]
        }
    });
    let mut cmd = Command::new(BIN);
    cmd.alone();
    worker.environment(&mut cmd);
    let hook = start(cmd.args(["ask-hook", "claude"]), &hook_input.to_string());

    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.shows("ask-source");
    window.press("ask-option-1");
    window.press("ask-send");

    let (code, out, err) = window.end_of(hook);
    assert_eq!(code, 0, "{err}");
    let reply: Value = serde_json::from_str(&out).expect("hook JSON");
    assert_eq!(
        reply["hookSpecificOutput"]["updatedInput"]["answers"]["Hook question?"],
        json!("Beta")
    );
}

#[test]
fn cross_profile_caller_is_refused_and_privacy_is_preserved() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let mut wrong_profile = worker.clone();
    wrong_profile.profile = "other-profile-id".to_owned();
    let refused = wrong_profile.ask(
        &["--to", &console.tab_id],
        &call(&[question("Sec", "Secret text?", &["One", "Two"])]),
    );
    let (code, _, err) = window.end_of(refused);
    assert_eq!(code, 1);
    assert!(err.contains("profile"), "{err}");

    // Single-choice multi-question bottom shortcut line includes ←→ Switch.
    let multi_q = worker.ask(
        &[],
        &call(&[
            question("Q1", "SuperSecretPrompt?", &["OptA", "OptB"]),
            question("Q2", "SecondPrompt?", &["OptC", "OptD"]),
        ]),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    assert!(
        window.texts().contains("←→ Switch"),
        "shortcut line missing ←→ Switch"
    );
    window.press("ask-option-0");
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(multi_q);

    // No question or answer text appears in msg.history.
    let hist = window.rpc("msg.history", json!({})).to_string();
    assert!(!hist.contains("SuperSecretPrompt"), "{hist}");
    assert!(!hist.contains("OptA"), "{hist}");
}

#[test]
fn folder_named_console_is_not_auto_console_and_to_precedence_prevents_shadowing_and_ambiguity() {
    let dir = std::env::temp_dir().join(format!("rt-folder-console-{}", std::process::id()));
    let console_dir = dir.join("console");
    std::fs::create_dir_all(&console_dir).unwrap();

    let mut window = Window::open();
    let worker = window.first_caller();
    // Open a tab whose folder basename is `console` without setting session_name.
    let opened = window.rpc(
        "tab.open",
        json!({ "folder": console_dir.to_string_lossy(), "focus": false }),
    );
    let folder_tab_id = opened["session_id"].as_u64().expect("session_id");
    let status = window.rpc("tab.status", json!({ "session_id": folder_tab_id }));
    let folder_uuid = status["tab_id"].as_str().expect("tab_id").to_owned();

    // Must NOT auto-route to the folder-named tab.
    let local = worker.ask(
        &[],
        &call(&[question("Local", "Stay here?", &["Yes", "No"])]),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    assert!(!window.has("ask-forwarded"));
    assert!(!window.has("ask-source"));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(local)["answers"][0]["chosen"],
        json!(["Yes"])
    );

    // Designate tab 1 (`folder_tab_id`) as console, rename both tabs to `"console"`.
    window.open_tab_menu(1);
    window.press("tab-menu-console");
    window.rpc(
        "tab.rename",
        json!({ "session_id": folder_tab_id, "session_name": "console" }),
    );
    window.rpc(
        "tab.rename",
        json!({ "session_id": worker.session, "session_name": "console" }),
    );
    // Ambiguous name must be rejected even though one of the two is designated console.
    let amb = worker.ask(
        &["--to", "console"],
        &call(&[question("Amb", "Ambiguous?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(amb);
    assert_eq!(code, 1);
    assert!(err.contains("ambiguous_target"), "{err}");

    // UUID still succeeds unambiguously.
    let by_uuid = worker.ask(
        &["--to", &folder_uuid],
        &call(&[question("Ok", "By uuid?", &["A", "B"])]),
    );
    window.open_questions();
    window.shows("ask-forwarded");
    window.rpc("tab.focus", json!({ "session_id": folder_tab_id }));
    window.open_questions();
    window.shows("ask-panel");
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(by_uuid)["answers"][0]["chosen"],
        json!(["A"])
    );

    // Another workspace's numeric session_id and UUID are rejected cleanly (and tab.rename forbids numeric/UUID names).
    let other_ws = window.open_workspace("shadow-check");
    let bad_num = worker.ask(
        &["--to", &other_ws.session.to_string()],
        &call(&[question("Num", "Bad num?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(bad_num);
    assert_eq!(code, 1, "expected numeric shadowing rejection: {err}");

    let bad_uuid = worker.ask(
        &["--to", &other_ws.tab_id],
        &call(&[question("Uuid", "Bad uuid?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(bad_uuid);
    assert_eq!(code, 1, "expected UUID shadowing rejection: {err}");

    // Folder basename equal to another workspace's numeric ID also cannot shadow numeric lookup.
    let num_dir = dir.join(other_ws.session.to_string());
    std::fs::create_dir_all(&num_dir).unwrap();
    let num_opened = window.rpc(
        "tab.open",
        json!({ "folder": num_dir.to_string_lossy(), "focus": false }),
    );
    let num_tab = num_opened["session_id"].as_u64().expect("session_id");
    window.open_tab_menu(2);
    window.press("tab-menu-console");
    let bad_folder_num = worker.ask(
        &["--to", &other_ws.session.to_string()],
        &call(&[question("FNum", "Bad folder num?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(bad_folder_num);
    assert_eq!(code, 1, "folder basename must not shadow numeric ID: {err}");
    assert_ne!(num_tab, other_ws.session);

    let _ = std::fs::remove_dir_all(&dir);
}

fn focus_id(window: &mut Window, id: &str) {
    window.shows(id);
    let runtime = window.harness.runtime_mut();
    runtime.queue().focus(id);
    runtime.flush().expect("flush focus");
    window.harness.draw();
    assert_eq!(
        window.focused().as_deref(),
        Some(id),
        "expected focus on {id}"
    );
}

fn stroke_key(
    window: &mut Window,
    key: Key,
    text: Option<&str>,
    modifiers: Modifiers,
    repeat: bool,
) -> surface_app::KeyOutcome {
    let mut stroke = surface_app::KeyStroke::new(Some(key), modifiers).with_repeat(repeat);
    if let Some(t) = text {
        stroke = stroke.with_text(t);
    }
    let outcome = window
        .harness
        .runtime_mut()
        .key_stroke(&stroke, || None)
        .expect("key_stroke");
    if let surface_app::KeyOutcome::Dispatch(ref ev) = outcome {
        window
            .harness
            .runtime_mut()
            .dispatch(ev.clone())
            .expect("dispatch");
    }
    window.harness.runtime_mut().flush().expect("flush");
    window.harness.draw();
    outcome
}

fn release_key(window: &mut Window, key: Key) {
    window.harness.runtime_mut().release_key(&key);
    window.harness.runtime_mut().flush().expect("flush");
    window.harness.draw();
}

#[test]
fn manual_forward_guards_source_front_change_blocks_held_enter_space_pty_leak_and_ignores_stale_confirm(
) {
    let wait_line = |window: &mut Window, caller: &Caller, want: &str| {
        let deadline = Instant::now() + LIMIT;
        while !window.screen(caller).lines().any(|l| l.trim() == want) {
            assert!(
                Instant::now() < deadline,
                "missing {want}: {}",
                window.screen(caller)
            );
            window.harness.take_wake(Duration::from_millis(20));
            window.harness.draw();
        }
    };

    let mut window = Window::open();
    let worker = window.first_caller();
    let term_id = format!("terminal-input-{}", worker.session);
    window.rpc(
        "tab.send",
        json!({
            "session_id": worker.session,
            "text": "sh -c 'n=0; echo READY; while IFS= read -r line; do n=$((n+1)); echo \"LINE-$n:[$line]\"; done'",
        }),
    );
    wait_line(&mut window, &worker, "READY");

    // Local q1 and q2 before any console exists.
    let q1 = worker.ask(&[], &call(&[question("Q1", "First local?", &["A", "B"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("q1 shown", |w| w.texts().contains("First local?"));
    let q2 = worker.ask(&[], &call(&[question("Q2", "Second local?", &["C", "D"])]));
    window.until("q2 queued", |w| w.texts().contains("Pending 1 / 2"));

    // Open a tab and designate it as console.
    let console = window.open_tab(Some("console-box"), false);
    window.open_tab_menu(1);
    window.press("tab-menu-console");

    // Press Forward, then cancel with Esc -> confirm bar closes.
    window.press("ask-forward");
    window.shows("ask-forward-confirm");
    window.key(Key::Escape, Modifiers::default());
    window.gone("ask-forward-confirm");

    // Re-open Forward, confirm via held Enter -> forwards q1, guards q2 for 500ms,
    // returns focus to terminal without leaking repeated Enter.
    window.press("ask-forward");
    focus_id(&mut window, "ask-forward-confirm");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    for _ in 0..3 {
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    }
    release_key(&mut window, Key::Enter);
    window.until("q2 exposed on worker", |w| {
        w.texts().contains("Second local?")
    });
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_err(),
        "worker newly exposed q2 must be guarded for 500ms after manual forward"
    );
    assert!(
        !window.screen(&worker).contains("LINE-1:"),
        "held Enter on Forward confirm leaked to PTY: {}",
        window.screen(&worker)
    );
    let_pass(&mut window, Duration::from_millis(600));

    // Confirm forward of q2 via held Space -> forwards q2, terminal gets focus,
    // trailing Space repeats must not leak into PTY.
    window.press("ask-forward");
    focus_id(&mut window, "ask-forward-confirm");
    stroke_key(
        &mut window,
        Key::Space,
        Some(" "),
        Modifiers::default(),
        false,
    );
    for _ in 0..2 {
        stroke_key(
            &mut window,
            Key::Space,
            Some(" "),
            Modifiers::default(),
            true,
        );
    }
    release_key(&mut window, Key::Space);
    window.until("worker terminal focus after Space forward", |w| {
        w.focused().as_deref() == Some(term_id.as_str())
    });
    let_pass(&mut window, Duration::from_millis(250));
    assert!(
        !window.screen(&worker).contains("LINE-1:"),
        "held Space on Forward confirm leaked to PTY: {}",
        window.screen(&worker)
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    wait_line(&mut window, &worker, "LINE-1:[]");

    // Console has [q1, q2] forwarded and now asks its own local question (behind them).
    let local_c = console.ask(&[], &call(&[question("LC", "Console local?", &["X", "Y"])]));
    // Unset console -> q1 & q2 return to worker; console's newly exposed local_c
    // must be guarded for 500ms before accepting interaction.
    window.focus_tab(&console);
    window.open_questions();
    window.until("q1 on console", |w| w.texts().contains("First local?"));
    window.until("local_c queued behind q1 and q2", |w| {
        w.texts().contains("Pending 1 / 3")
    });
    window.open_tab_menu(1);
    window.press("tab-menu-console");
    window.until("local_c exposed on console", |w| {
        w.texts().contains("Console local?")
    });
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_err(),
        "old console newly exposed local question must be guarded for 500ms on unset"
    );
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(local_c)["answers"][0]["chosen"],
        json!(["X"])
    );

    // Answer returned q1 and q2 on worker.
    window.focus_tab(&worker);
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q1)["answers"][0]["chosen"], json!(["A"]));
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q2)["answers"][0]["chosen"], json!(["C"]));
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
fn hook_fallback_targets_origin_tab_and_clears_rustermd_panel_on_origin() {
    let (daemon, daemon_socket, asking) = daemon_that_hears("hook-fallback");
    let mut window = Window::on(daemon_socket);
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");
    hears(&mut window, &asking, &[]);

    let hook_input = json!({
        "tool_name": "AskUserQuestion",
        "tool_input": {
            "questions": [{
                "question": "Hook timeout question?",
                "header": "Hook",
                "multiSelect": false,
                "options": [
                    {"label": "Alpha", "description": "First"},
                    {"label": "Beta", "description": "Second"}
                ]
            }]
        }
    });
    let mut cmd = Command::new(BIN);
    cmd.alone();
    worker.environment(&mut cmd);
    let hook = start(
        cmd.args(["ask-hook", "claude", "--timeout", "2"]),
        &hook_input.to_string(),
    );

    hears(&mut window, &asking, &[console.session, worker.session]);

    let (code, out, err) = window.end_of(hook);
    assert_eq!(code, 0, "{err}");
    assert!(out.trim().is_empty(), "hook fallback must be empty: {out}");

    // Console must NOT tell the user to answer in console's terminal.
    window.focus_tab(&console);
    window.open_questions();
    window.harness.draw();
    assert!(
        !window.texts().contains("went back to the agent"),
        "console must not receive went-back notice: {}",
        window.texts()
    );

    // Origin tab gets the went-back notice and rustermd clears origin from panels.
    window.focus_tab(&worker);
    window.open_questions();
    window.shows("ask-notice");
    assert!(
        window.texts().contains("went back to the agent"),
        "origin must show went-back notice: {}",
        window.texts()
    );
    hears(&mut window, &asking, &[console.session]);
    window.focus_tab(&console);
    window.open_questions();
    window.press("ask-notice-dismiss");
    hears(&mut window, &asking, &[]);
    daemon.shutdown();
}

#[test]
fn worker_with_local_and_forwarded_shows_both_and_console_self_front_shows_next_source() {
    let mut window = Window::open();
    let worker = window.first_caller();
    // Worker asks locally before any console exists.
    let local_q = worker.ask(&[], &call(&[question("Loc", "Local q?", &["A", "B"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("local_q shown", |w| w.texts().contains("Local q?"));

    // Designate tab 1 as console.
    let console = window.open_tab(Some("console-tab"), false);
    window.open_tab_menu(1);
    window.press("tab-menu-console");

    // Worker asks second question -> auto-routes to console while local_q stays on worker.
    let fwd_q = worker.ask(&[], &call(&[question("Fwd", "Forwarded q?", &["C", "D"])]));
    window.until("both ask-forwarded and ask-panel visible on worker", |w| {
        w.has("ask-forwarded") && w.has("ask-panel")
    });

    // Clean up both, then test console self-front showing Next: <worker>.
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(local_q);
    window.focus_tab(&console);
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(fwd_q);

    // Console asks its own front question, then worker asks behind it.
    let self_q = console.ask(&[], &call(&[question("Self", "Console q?", &["S1", "S2"])]));
    window.until("self_q shown", |w| w.texts().contains("Console q?"));
    let worker_q = worker.ask(&[], &call(&[question("W", "Worker q?", &["W1", "W2"])]));
    window.until("Pending 1 / 2", |w| w.texts().contains("Pending 1 / 2"));
    assert!(
        window.has("ask-queue-next"),
        "console self-front must preview next queued worker source: {}",
        window.texts()
    );
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(self_q);
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(worker_q);
}

#[test]
fn origin_already_waiting_does_not_duplicate_waiting_count_or_tab_status() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    // Worker reports Waiting via OSC 7501 (`state=blocked` -> Status::Waiting) before calling rusterm ask.
    window.rpc(
        "tab.send",
        json!({
            "session_id": worker.session,
            "text": "printf '\\033]7501;state=blocked:app=claude-code\\007'",
        }),
    );
    let deadline = Instant::now() + LIMIT;
    while window.rpc("tab.status", json!({ "session_id": worker.session }))["status"]
        != json!("waiting")
    {
        assert!(Instant::now() < deadline, "worker did not report waiting");
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }

    // Worker asks -> auto-routes to console.
    let asked = worker.ask(&[], &call(&[question("Ded", "Dedupe me?", &["Yes", "No"])]));
    let deadline = Instant::now() + LIMIT;
    while window.rpc("tab.status", json!({ "session_id": console.session }))["status"]
        != json!("waiting")
    {
        assert!(
            Instant::now() < deadline,
            "question did not route to console"
        );
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }

    let ws_list = window.rpc("workspace.list", json!({}));
    assert_eq!(
        ws_list["workspaces"][0]["waiting"],
        json!(1),
        "workspace waiting count must not double-count origin + console: {ws_list}"
    );
    assert_eq!(
        window.status(&worker),
        "running",
        "forwarded origin must not stay Waiting while console owns the actionable question"
    );
    window.focus_tab(&worker);
    window.key(Key::Character("j".into()), cmd_j());
    assert_eq!(
        window.rpc("tab.status", json!({ "session_id": console.session }))["active"],
        json!(true),
        "Cmd+J must land on console"
    );
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(asked);
}

#[test]
fn cli_timeout_auto_routed_removes_question_everywhere_and_notifies_console() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let asked = worker.ask(
        &["--timeout", "1"],
        &call(&[question("Slow", "Will time out?", &["A", "B"])]),
    );
    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.shows("ask-source");

    let (code, out, err) = window.end_of(asked);
    assert_eq!(code, 0, "{err}");
    let reply: Value = serde_json::from_str(&out).expect("timeout JSON");
    assert_eq!(
        reply,
        json!({ "result": "not_answered", "reason": "timeout" })
    );
    window.gone("ask-panel");
    window.shows("ask-notice");
    window.focus_tab(&worker);
    window.harness.draw();
    assert!(
        !window.has("ask-forwarded"),
        "origin waiting strip must be cleared on CLI timeout"
    );
}

#[test]
fn mcp_auto_routes_without_to_and_returns_exact_result() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let mut mcp = worker.mcp();
    let mut mcp_in = mcp.stdin.take().unwrap();
    let mcp_out = mcp.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let reader = BufReader::new(mcp_out);
        for line in reader.lines() {
            let line = line.expect("mcp line");
            let value: Value = serde_json::from_str(&line).expect("mcp JSON");
            if value["id"] == 2 {
                let _ = tx.send(value);
                break;
            }
        }
    });
    writeln!(
        mcp_in,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }
        })
    )
    .unwrap();
    writeln!(
        mcp_in,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "rusterm_ask_user",
                "arguments": {
                    "questions": [question("Auto", "MCP auto question?", &["Yes", "No"])]
                }
            }
        })
    )
    .unwrap();
    mcp_in.flush().unwrap();

    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-source");
    window.until("mcp auto prompt", |w| {
        w.texts().contains("MCP auto question?")
    });
    window.press("ask-option-1");
    window.press("ask-send");

    let deadline = Instant::now() + LIMIT;
    let reply = loop {
        if let Ok(value) = rx.try_recv() {
            break value;
        }
        assert!(Instant::now() < deadline, "MCP reply timed out");
        window.harness.take_wake(Duration::from_millis(10));
        window.harness.draw();
    };
    assert_eq!(reply["result"]["isError"], json!(false));
    let payload: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        payload,
        json!({ "result": "answered", "answers": [{ "name": "Auto", "chosen": ["No"], "own": null }] })
    );
    drop(mcp_in);
    let _ = mcp.wait();
}

#[test]
fn cross_profile_console_uuid_is_rejected_without_leaking_to_other_profile() {
    let mut window = Window::open();
    let default_worker = window.first_caller();

    // Create a second profile "Work" via UI, mirroring tests/ask_user.rs:1716.
    window.press("profile-menu-button");
    window.press("profile-add");
    window
        .harness
        .runtime_mut()
        .dispatch(Event::Text("Work".into()))
        .expect("profile text");
    window.harness.draw();
    window.press("profile-confirm");
    window.press("profile-close");
    window.shows("empty-connect");

    // Open a live workspace + console tab inside profile "Work".
    let work_ws = window.open_workspace("work-proj");
    window.rpc(
        "tab.rename",
        json!({ "session_id": work_ws.session, "session_name": "console" }),
    );
    assert_ne!(
        work_ws.profile, default_worker.profile,
        "Work console must live in a different profile"
    );

    // Default worker explicitly targets Work's live console UUID -> must reject cleanly.
    let refused = default_worker.ask(
        &["--to", &work_ws.tab_id],
        &call(&[question("Cross", "Cross profile secret?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(refused);
    assert_eq!(code, 1, "cross-profile UUID must be refused: {err}");
    assert!(
        err.contains("not this workspace's live console")
            || err.contains("no live console")
            || err.contains("profile"),
        "{err}"
    );
    window.harness.draw();
    assert!(
        !window.has("ask-panel"),
        "Work profile must not receive leaked question"
    );
    assert!(
        !window.texts().contains("Cross profile secret?"),
        "Work profile UI must not leak question text"
    );
}

#[test]
fn console_queue_accepts_more_than_four_across_sources_while_origin_cap_is_four() {
    let mut window = Window::open();
    let console = window.first_caller();
    let w1 = window.open_tab(Some("worker-one"), false);
    let w2 = window.open_tab(Some("worker-two"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let mut calls = Vec::new();
    for i in 0..4 {
        let q = w1.ask(
            &[],
            &call(&[question(
                &format!("W1-{i}"),
                &format!("W1 question {i}?"),
                &["A", "B"],
            )]),
        );
        if i == 0 {
            window.shows("inspector-waiting-dot");
            window.open_questions();
        }
        let expected = format!("Pending 1 / {}", i + 1);
        window.until(&expected, |w| w.texts().contains(&expected));
        calls.push((format!("W1-{i}"), q));
    }

    // 5th pending question from w1 is rejected by per-origin cap (4).
    let over = w1.ask(
        &[],
        &call(&[question("W1-4", "Too many from w1?", &["A", "B"])]),
    );
    let (code, _, err) = window.end_of(over);
    assert_eq!(code, 1);
    assert!(err.contains("4 questions of this tab"), "{err}");

    // w2 can still queue 2 more questions into the same console (total = 6 > 4!).
    for i in 0..2 {
        let q = w2.ask(
            &[],
            &call(&[question(
                &format!("W2-{i}"),
                &format!("W2 question {i}?"),
                &["C", "D"],
            )]),
        );
        let expected = format!("Pending 1 / {}", 5 + i);
        window.until(&expected, |w| w.texts().contains(&expected));
        calls.push((format!("W2-{i}"), q));
    }

    // Answer all 6 queued questions in FIFO order, verifying exact-once reply each.
    window.focus_tab(&console);
    for (idx, (name, child)) in calls.into_iter().enumerate() {
        if idx > 0 {
            let_pass(&mut window, Duration::from_millis(600));
        }
        window.shows("ask-option-0");
        window.press("ask-option-0");
        window.press("ask-send");
        let (code, out, err) = window.end_of(child);
        assert_eq!(code, 0, "{name}: {err}");
        assert_eq!(out.lines().count(), 1, "{name}: {out}");
        let reply: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(reply["result"], json!("answered"));
        assert_eq!(reply["answers"][0]["name"], json!(name));
    }
    window.gone("ask-panel");
}

#[test]
fn auto_ask_blocks_both_origin_and_console_until_answered() {
    let (daemon, daemon_socket, asking) = daemon_that_hears("auto-ask-both");
    let mut window = Window::on(daemon_socket);
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");
    hears(&mut window, &asking, &[]);

    let asked = worker.ask(&[], &call(&[question("AA", "Block both?", &["Y", "N"])]));
    hears(&mut window, &asking, &[console.session, worker.session]);

    window.focus_tab(&console);
    window.open_questions();
    window.shows("ask-panel");
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(asked)["answers"][0]["chosen"],
        json!(["Y"])
    );
    hears(&mut window, &asking, &[]);
    daemon.shutdown();
}

#[test]
fn console_last_question_cancel_keeps_notice_locked_until_cmd_j_jumps_and_clears_lock() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    let other = window.open_workspace("other-proj");
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let mut last_q = worker.ask(&[], &call(&[question("Last", "Last q?", &["A", "B"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("last_q shown on console", |w| w.texts().contains("Last q?"));
    let other_q = other.ask(&[], &call(&[question("Oth", "Other ws q?", &["X", "Y"])]));
    let deadline = Instant::now() + LIMIT;
    while window.rpc("tab.status", json!({ "session_id": other.session }))["status"]
        != json!("waiting")
    {
        assert!(Instant::now() < deadline, "other_q did not become waiting");
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }

    // Focus console's last question option directly, then kill caller.
    window.focus_tab(&console);
    focus_id(&mut window, "ask-option-0");
    last_q.kill().unwrap();
    last_q.wait().unwrap();
    window.shows("ask-notice");
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Tab, Shift+Tab, Enter, Space must remain trapped on ask-notice.
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    window.key(Key::Tab, Modifiers::default());
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-notice"),
        "Tab must stay trapped on last forwarded safe notice"
    );
    window.key(Key::Tab, shift);
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-notice"),
        "Shift+Tab must stay trapped on last forwarded safe notice"
    );
    window.key(Key::Enter, Modifiers::default());
    window.key(Key::Space, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Cmd+J jumps straight to other-proj's waiting panel and clears console's lock.
    window.key(Key::Character("j".into()), cmd_j());
    let on = window.focused().unwrap_or_default();
    assert!(
        on.starts_with("ask-option-"),
        "Cmd+J must jump to other waiting tab's option, got {on}"
    );
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(other_q)["answers"][0]["chosen"],
        json!(["X"])
    );

    // A future question routed back to console must NOT stay locked.
    window.focus_tab(&console);
    let next_q = worker.ask(&[], &call(&[question("Next", "Future q?", &["N1", "N2"])]));
    window.until("next_q shown on console", |w| {
        w.texts().contains("Future q?")
    });
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_ok(),
        "future question on console must be immediately interactive after Cmd+J cleared lock"
    );
    window.press("ask-send");
    assert_eq!(
        window.answer_of(next_q)["answers"][0]["chosen"],
        json!(["N1"])
    );
}

#[test]
fn console_a_and_b_both_cancel_then_cmd_j_leaves_future_question_unlocked() {
    let mut window = Window::open();
    let console = window.first_caller();
    let wa = window.open_tab(Some("worker-a"), false);
    let wb = window.open_tab(Some("worker-b"), false);
    let wc = window.open_tab(Some("worker-c"), false);
    let other = window.open_workspace("other-proj");
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let mut qa = wa.ask(&[], &call(&[question("QA", "Cancel A?", &["A1", "A2"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("qa shown", |w| w.texts().contains("Cancel A?"));
    let mut qb = wb.ask(&[], &call(&[question("QB", "Cancel B?", &["B1", "B2"])]));
    window.until("qb queued", |w| w.texts().contains("Pending 1 / 2"));
    let other_q = other.ask(&[], &call(&[question("Oth", "Other q?", &["O1", "O2"])]));
    let deadline = Instant::now() + LIMIT;
    while window.rpc("tab.status", json!({ "session_id": other.session }))["status"]
        != json!("waiting")
    {
        assert!(Instant::now() < deadline, "other_q did not become waiting");
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }

    // Focus A directly, cancel A (locks B), then cancel B too (0 waiting on console).
    window.focus_tab(&console);
    focus_id(&mut window, "ask-option-0");
    qa.kill().unwrap();
    qa.wait().unwrap();
    window.shows("ask-notice");
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    qb.kill().unwrap();
    qb.wait().unwrap();
    window.gone("ask-panel");
    window.shows("ask-notice");

    // Tab/Shift+Tab still stay on notice while locked.
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    window.key(Key::Tab, Modifiers::default());
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-notice"),
        "Tab must stay trapped after A and B both cancel"
    );
    window.key(Key::Tab, shift);
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Cmd+J jumps to other-proj and clears console's lock.
    window.key(Key::Character("j".into()), cmd_j());
    let on = window.focused().unwrap_or_default();
    assert!(
        on.starts_with("ask-option-"),
        "expected option focus, got {on}"
    );
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(other_q)["answers"][0]["chosen"],
        json!(["O1"])
    );

    // Worker C sends a new question to console -> must NOT be locked!
    let qc = wc.ask(&[], &call(&[question("QC", "Fresh C?", &["C1", "C2"])]));
    window.focus_tab(&console);
    window.until("qc shown on console", |w| w.texts().contains("Fresh C?"));
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_ok(),
        "future question C on console must not remain locked after A+B cancel + Cmd+J"
    );
    window.press("ask-send");
    assert_eq!(window.answer_of(qc)["answers"][0]["chosen"], json!(["C1"]));
}

#[test]
fn escape_on_notice_copy_and_dismiss_buttons_unlocks_safe_notice_without_clipboard() {
    let mut window = Window::open();
    let console = window.first_caller();
    let term_id = format!("terminal-input-{}", console.session);
    let wa = window.open_tab(Some("worker-a"), false);
    let wb = window.open_tab(Some("worker-b"), false);
    let wc = window.open_tab(Some("worker-c"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let mut qa = wa.ask(&[], &call(&[question("QA", "Q A?", &["A1", "A2"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("qa shown", |w| w.texts().contains("Q A?"));
    let mut qb = wb.ask(&[], &call(&[question("QB", "Q B?", &["B1", "B2"])]));
    window.until("qb queued", |w| w.texts().contains("Pending 1 / 2"));
    let qc = wc.ask(&[], &call(&[question("QC", "Q C?", &["C1", "C2"])]));
    window.until("qc queued", |w| w.texts().contains("Pending 1 / 3"));

    // Focus A, cancel A -> locks B behind ask-notice.
    window.key(Key::Character("j".into()), cmd_j());
    qa.kill().unwrap();
    qa.wait().unwrap();
    window.shows("ask-notice");
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    // Simulate focus on Copy button (do NOT press/activate Copy, never touch clipboard).
    focus_id(&mut window, "ask-notice-copy");
    window.key(Key::Escape, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some(term_id.as_str()));
    let_pass(&mut window, Duration::from_millis(600));
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_ok(),
        "Esc on ask-notice-copy must unlock safe notice"
    );

    // Cancel B -> locks C behind ask-notice. Simulate focus on Dismiss button, press Esc.
    window.key(Key::Character("j".into()), cmd_j());
    qb.kill().unwrap();
    qb.wait().unwrap();
    window.until("qc at front", |w| w.texts().contains("Q C?"));
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));

    focus_id(&mut window, "ask-notice-dismiss");
    window.key(Key::Escape, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some(term_id.as_str()));
    let_pass(&mut window, Duration::from_millis(600));
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_ok(),
        "Esc on ask-notice-dismiss must unlock safe notice"
    );
    window.press("ask-send");
    assert_eq!(window.answer_of(qc)["answers"][0]["chosen"], json!(["C1"]));
}

#[test]
fn console_cancel_notice_avoids_console_terminal_prompt_and_forward_confirm_blocks_modified_keys() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    // Part A: cancelled forwarded question on console must NOT tell user to type in console's terminal.
    let mut fwd = worker.ask(&[], &call(&[question("Fwd", "Cancel fwd?", &["A", "B"])]));
    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("fwd shown", |w| w.texts().contains("Cancel fwd?"));
    fwd.kill().unwrap();
    fwd.wait().unwrap();
    window.shows("ask-notice");
    let notice = window.texts();
    assert!(notice.contains("Nothing was sent"), "{notice}");
    assert!(
        !notice.contains("write to it in the terminal")
            && !notice.contains("Answer it in the terminal"),
        "console cancel notice must not point to console's terminal:\n{notice}"
    );
    assert!(
        notice.contains("auth-worker"),
        "console cancel notice should name the source tab:\n{notice}"
    );
    window.press("ask-notice-dismiss");

    // Hook fallback on console also uses neutral/source copy, while origin keeps went-back copy.
    let hook_input = json!({
        "tool_name": "AskUserQuestion",
        "tool_input": {
            "questions": [{
                "question": "Hook fallback neutral?",
                "header": "Hook",
                "multiSelect": false,
                "options": [
                    {"label": "Yes", "description": "Pick yes"},
                    {"label": "No", "description": "Pick no"}
                ]
            }]
        }
    });
    let mut cmd = Command::new(BIN);
    cmd.alone();
    worker.environment(&mut cmd);
    let hook = start(
        cmd.args(["ask-hook", "claude", "--timeout", "1"]),
        &hook_input.to_string(),
    );
    let (code, _, err) = window.end_of(hook);
    assert_eq!(code, 0, "{err}");
    window.focus_tab(&console);
    window.shows("ask-notice");
    let c_notice = window.texts();
    assert!(
        !c_notice.contains("write to it in the terminal")
            && !c_notice.contains("Answer it in the terminal"),
        "console hook-fallback notice must not point to console's terminal:\n{c_notice}"
    );
    window.press("ask-notice-dismiss");
    window.focus_tab(&worker);
    window.shows("ask-notice");
    assert!(
        window.texts().contains("Answer it in the terminal"),
        "origin hook-fallback notice must still say Answer it in the terminal"
    );
    window.press("ask-notice-dismiss");

    // Part B: Unset console so worker asks locally, then re-designate console and test
    // Shift/Ctrl/Alt/Cmd + Enter/Space on ask-forward-confirm and ask-forward-cancel.
    window.open_tab_menu(0);
    window.press("tab-menu-console");
    let local = worker.ask(&[], &call(&[question("Mod", "Guard mod?", &["A", "B"])]));
    window.until("local shown", |w| w.texts().contains("Guard mod?"));
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    window.press("ask-forward");
    window.shows("ask-forward-confirm");
    let mods = [
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
        Modifiers {
            control: true,
            ..Modifiers::default()
        },
        Modifiers {
            alt: true,
            ..Modifiers::default()
        },
        Modifiers {
            meta: true,
            ..Modifiers::default()
        },
    ];
    focus_id(&mut window, "ask-forward-confirm");
    for m in mods {
        stroke_key(&mut window, Key::Enter, None, m, false);
        assert!(
            window.has("ask-forward-confirm") && !window.has("ask-forwarded"),
            "modified Enter {m:?} must not trigger ask-forward-confirm"
        );
        stroke_key(&mut window, Key::Space, Some(" "), m, false);
        assert!(
            window.has("ask-forward-confirm") && !window.has("ask-forwarded"),
            "modified Space {m:?} must not trigger ask-forward-confirm"
        );
    }
    focus_id(&mut window, "ask-forward-cancel");
    for m in mods {
        stroke_key(&mut window, Key::Enter, None, m, false);
        assert!(
            window.has("ask-forward-confirm"),
            "modified Enter {m:?} must not trigger ask-forward-cancel"
        );
        stroke_key(&mut window, Key::Space, Some(" "), m, false);
        assert!(
            window.has("ask-forward-confirm"),
            "modified Space {m:?} must not trigger ask-forward-cancel"
        );
    }
    // Unmodified Enter on ask-forward-confirm forwards cleanly.
    focus_id(&mut window, "ask-forward-confirm");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    release_key(&mut window, Key::Enter);
    window.shows("ask-forwarded");
    window.focus_tab(&console);
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(local)["answers"][0]["chosen"],
        json!(["A"])
    );
}

#[test]
fn cancel_and_forwarding_never_steal_focus_from_another_tab_or_terminal() {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker = window.open_tab(Some("auth-worker"), false);
    let background_worker = window.open_tab(Some("background-worker"), false);
    let console_term = format!("terminal-input-{}", console.session);
    let background_worker_term = format!("terminal-input-{}", background_worker.session);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    // 1. Focus `background-worker` terminal; forwarding q1 to console must keep it active & focused.
    window.focus_tab(&background_worker);
    focus_id(&mut window, &background_worker_term);
    let mut q1 = worker.ask(&[], &call(&[question("F1", "Route q1?", &["A", "B"])]));
    let deadline = Instant::now() + LIMIT;
    while window.rpc("tab.status", json!({ "session_id": console.session }))["status"]
        != json!("waiting")
    {
        assert!(Instant::now() < deadline, "q1 did not route to console");
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }
    assert_eq!(
        window.rpc(
            "tab.status",
            json!({ "session_id": background_worker.session })
        )["active"],
        json!(true)
    );
    assert_eq!(
        window.focused().as_deref(),
        Some(background_worker_term.as_str()),
        "forwarding q1 must not steal focus from background-worker terminal"
    );

    // 2. Kill q1 while user stays in `background-worker` -> must keep it active & focused.
    q1.kill().unwrap();
    q1.wait().unwrap();
    let_pass(&mut window, Duration::from_millis(200));
    assert_eq!(
        window.rpc(
            "tab.status",
            json!({ "session_id": background_worker.session })
        )["active"],
        json!(true)
    );
    assert_eq!(
        window.focused().as_deref(),
        Some(background_worker_term.as_str()),
        "cancelling q1 must not steal focus from background-worker terminal"
    );

    // 3. Focus console's own terminal (not the ask panel); asking & cancelling q2 must not steal focus.
    window.focus_tab(&console);
    window.open_questions();
    window.press("ask-notice-dismiss");
    focus_id(&mut window, &console_term);
    let mut q2 = worker.ask(&[], &call(&[question("F2", "Route q2?", &["C", "D"])]));
    window.until("q2 on console", |w| w.texts().contains("Route q2?"));
    assert_eq!(
        window.focused().as_deref(),
        Some(console_term.as_str()),
        "incoming forwarded q2 must not steal focus from console terminal"
    );
    q2.kill().unwrap();
    q2.wait().unwrap();
    window.shows("ask-notice");
    assert_eq!(
        window.focused().as_deref(),
        Some(console_term.as_str()),
        "cancelling q2 must not steal focus from console terminal to ask-notice"
    );
    window.press("ask-notice-dismiss");

    // 4. Focus `background-worker` terminal again; switch console A -> B and unset B while user stays there.
    let _console_b = window.open_tab(Some("console-b"), false);
    window.focus_tab(&background_worker);
    focus_id(&mut window, &background_worker_term);
    let q3 = worker.ask(&[], &call(&[question("F3", "Route q3?", &["E", "F"])]));
    let deadline = Instant::now() + LIMIT;
    while window.rpc("tab.status", json!({ "session_id": console.session }))["status"]
        != json!("waiting")
    {
        assert!(Instant::now() < deadline, "q3 did not route to console");
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }
    window.open_tab_menu(3);
    window.press("tab-menu-console");
    window.harness.draw();
    assert_eq!(
        window.rpc(
            "tab.status",
            json!({ "session_id": background_worker.session })
        )["active"],
        json!(true)
    );
    assert_eq!(
        window.focused().as_deref(),
        Some(background_worker_term.as_str()),
        "switching console must not steal focus from background-worker terminal"
    );
    window.open_tab_menu(3);
    window.press("tab-menu-console");
    window.harness.draw();
    assert_eq!(
        window.rpc(
            "tab.status",
            json!({ "session_id": background_worker.session })
        )["active"],
        json!(true)
    );
    assert_eq!(
        window.focused().as_deref(),
        Some(background_worker_term.as_str()),
        "unsetting console must not steal focus from background-worker terminal"
    );

    // Clean up returned q3 on worker.
    window.focus_tab(&worker);
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q3)["answers"][0]["chosen"], json!(["E"]));
}

#[test]
fn designated_console_persists_across_reload_with_new_session_id_and_same_tab_id() {
    let dir = std::env::temp_dir().join(format!(
        "rt-console-reload-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("workspaces.json");

    let (old_console_session, old_console_uuid, old_worker_uuid) = {
        let mut window = Window::open_with(
            socket_path("no-daemon"),
            Some(store.clone()),
            Arc::new(NoopNotifier),
        );
        let worker = window.first_caller();
        let console = window.open_tab(Some("ops-lead"), false);
        window.open_tab_menu(1);
        window.press("tab-menu-console");
        window.rpc(
            "tab.rename",
            json!({ "session_id": console.session, "session_name": "renamed-lead" }),
        );
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(raw) = std::fs::read_to_string(&store) {
                if let Ok(saved) = serde_json::from_str::<Value>(&raw) {
                    if saved["workspaces"][0]["console_tab_id"] == json!(console.tab_id) {
                        break;
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "workspaces.json did not persist console_tab_id"
            );
            window.harness.take_wake(Duration::from_millis(20));
            window.harness.draw();
        }
        (console.session, console.tab_id, worker.tab_id)
    };

    // Reload from the saved workspaces.json. Open an extra tab first so waking
    // the restored console tab assigns a strictly different numeric session_id
    // while keeping the exact same tab_id.
    let mut reloaded = Window::open_with(
        socket_path("no-daemon"),
        Some(store.clone()),
        Arc::new(NoopNotifier),
    );
    let _extra = reloaded.open_tab(Some("extra"), false);
    let woken_worker = reloaded.rpc("tab.focus", json!({ "session_id": old_worker_uuid }));
    let woken_console = reloaded.rpc("tab.focus", json!({ "session_id": old_console_uuid }));
    let new_console_session = woken_console["session_id"].as_u64().expect("session_id");
    assert_eq!(woken_console["tab_id"], json!(old_console_uuid));
    assert_eq!(woken_worker["tab_id"], json!(old_worker_uuid));
    assert_ne!(
        new_console_session, old_console_session,
        "reload must exercise a changed numeric session_id"
    );

    let worker = Caller {
        socket: reloaded.socket.clone(),
        session: woken_worker["session_id"].as_u64().expect("worker session"),
        profile: woken_worker["profile_id"]
            .as_str()
            .expect("profile")
            .to_owned(),
        tab_id: old_worker_uuid,
    };

    // Worker asks without `--to` -> must still auto-route to renamed-lead by saved tab_id.
    let asked = worker.ask(
        &[],
        &call(&[question("Rel", "After reload?", &["Yes", "No"])]),
    );
    reloaded.rpc("tab.focus", json!({ "session_id": new_console_session }));
    reloaded.shows("inspector-waiting-dot");
    reloaded.open_questions();
    reloaded.shows("ask-panel");
    reloaded.shows("ask-source");
    reloaded.press("ask-option-0");
    reloaded.press("ask-send");
    assert_eq!(
        reloaded.answer_of(asked),
        json!({ "result": "answered", "answers": [{ "name": "Rel", "chosen": ["Yes"], "own": null }] })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_source_mixed_self_ask_switches_to_busy_console_and_back_preserving_fifo_and_edit_draft() {
    let mut window = Window::open();
    let console_a = window.first_caller();
    let console_b = window.open_tab(Some("console-b"), false);
    let w1 = window.open_tab(Some("worker-1"), false);
    let w2 = window.open_tab(Some("worker-2"), false);
    // Console B asks its own local question BEFORE A is designated as console,
    // so B genuinely holds its own pending front question.
    let q_b_own = console_b.ask(
        &[],
        &call(&[question("BOwn", "B local front?", &["B1", "B2"])]),
    );
    window.focus_tab(&console_b);
    window.open_questions();
    window.until("q_b_own on B", |w| w.texts().contains("B local front?"));

    // Now designate Console A (tab 0) as the workspace console.
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    // Console A receives: W1 (2-question single+multi), A self-ask, W2.
    let q_w1 = w1.ask(
        &[],
        &json!({
            "questions": [
                {
                    "name": "SingleQ",
                    "question": "Pick single?",
                    "multiple": false,
                    "options": [
                        { "label": "S1", "description": "First" },
                        { "label": "S2", "description": "Second" }
                    ]
                },
                {
                    "name": "MultiQ",
                    "question": "Pick multi?",
                    "multiple": true,
                    "options": [
                        { "label": "M1", "description": "First" },
                        { "label": "M2", "description": "Second" }
                    ]
                }
            ]
        }),
    );
    window.focus_tab(&console_a);
    window.until("q_w1 shown on A", |w| w.texts().contains("Pick single?"));
    let q_a_self = console_a.ask(
        &[],
        &call(&[question("ASelf", "A local question?", &["A1", "A2"])]),
    );
    window.until("Pending 1 / 2 on A", |w| {
        w.texts().contains("Pending 1 / 2")
    });
    let q_w2 = w2.ask(&[], &call(&[question("W2Q", "From W2?", &["W2A", "W2B"])]));
    window.until("Pending 1 / 3 on A", |w| {
        w.texts().contains("Pending 1 / 3")
    });

    // Draft W1: S2 on Q1 (single-choice click auto-advances to Q2), M1+M2 + custom text on Q2, advance to Review, enter Edit mode on Q1.
    window.press("ask-option-1");
    window.until("Q2 shown", |w| w.texts().contains("Pick multi?"));
    window.press("ask-option-0");
    window.press("ask-option-1");
    window.write_own("w1-multi-draft");
    window.press("ask-send");
    window.shows("ask-row-0");
    window.press("ask-row-0");
    window.shows("ask-cancel");

    // Switch console A -> busy B: A keeps only q_a_self; B keeps q_b_own at front with Pending 1 / 3.
    window.open_tab_menu(1);
    window.press("tab-menu-console");
    window.harness.draw();
    assert!(!window.has("ask-source"), "A must keep only local q_a_self");
    assert!(window.texts().contains("A local question?"));

    window.focus_tab(&console_b);
    window.until("B keeps local front with 3 total", |w| {
        w.texts().contains("B local front?") && w.texts().contains("Pending 1 / 3")
    });
    assert!(
        window.texts().contains("Next: worker-1"),
        "B must preview moved worker-1 behind B's own question: {}",
        window.texts()
    );

    // Switch console BACK B -> A: B keeps only q_b_own; A has q_a_self at front followed by W1, W2.
    window.open_tab_menu(0);
    window.press("tab-menu-console");
    window.harness.draw();
    assert!(window.texts().contains("B local front?"));
    assert!(!window.has("ask-queue-next"), "B must keep only q_b_own");

    window.focus_tab(&console_a);
    window.until("A has local front with W1 behind", |w| {
        w.texts().contains("A local question?") && w.texts().contains("Pending 1 / 3")
    });
    assert!(window.texts().contains("Next: worker-1"));

    // Answer q_a_self on A.
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(q_a_self)["answers"][0]["chosen"],
        json!(["A1"])
    );

    // W1 becomes front on A STILL in Review Edit mode with picks and custom text intact.
    let_pass(&mut window, Duration::from_millis(600));
    window.until("W1 restored", |w| w.texts().contains("Pick single?"));
    assert!(
        window.has("ask-cancel"),
        "W1 must preserve Review Edit mode across console round-trip"
    );
    window.press("ask-cancel");
    window.shows("ask-row-0");
    let review = window.texts();
    assert!(review.contains("S2"), "review lost S2: {review}");
    assert!(
        review.contains("w1-multi-draft"),
        "review lost custom draft: {review}"
    );
    window.press("ask-send");
    assert_eq!(
        window.answer_of(q_w1),
        json!({
            "result": "answered",
            "answers": [
                { "name": "SingleQ", "chosen": ["S2"], "own": null },
                { "name": "MultiQ", "chosen": ["M1", "M2"], "own": "w1-multi-draft" }
            ]
        })
    );

    // Answer W2 on A, then B's own question on B.
    let_pass(&mut window, Duration::from_millis(600));
    window.until("W2 shown", |w| w.texts().contains("From W2?"));
    window.press("ask-option-1");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(q_w2)["answers"][0]["chosen"],
        json!(["W2B"])
    );

    window.focus_tab(&console_b);
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(q_b_own)["answers"][0]["chosen"],
        json!(["B1"])
    );
}

#[test]
fn mcp_invalid_to_returns_is_error_and_mcp_cancel_or_queued_cli_timeout_preserve_other_callers() {
    let mut window = Window::open();
    let console = window.first_caller();
    let w1 = window.open_tab(Some("worker-1"), false);
    let w2 = window.open_tab(Some("worker-2"), false);
    let w3 = window.open_tab(Some("worker-3"), false);
    let other_ws = window.open_workspace("other-ws");
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    // 1. MCP `rusterm_ask_user` with invalid `to` (non-console & cross-workspace UUID).
    let mut mcp1 = w1.mcp();
    let mut mcp1_in = mcp1.stdin.take().unwrap();
    let mcp1_out = mcp1.stdout.take().unwrap();
    let (tx1, rx1) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(mcp1_out).lines().map_while(Result::ok) {
            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                if val["id"] == 2 || val["id"] == 3 {
                    let _ = tx1.send(val);
                }
            }
        }
    });
    writeln!(
        mcp1_in,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})
    )
    .unwrap();
    for (req_id, bad_target) in [(2, "worker-2".to_owned()), (3, other_ws.tab_id.clone())] {
        writeln!(
            mcp1_in,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/call",
                "params": {
                    "name": "rusterm_ask_user",
                    "arguments": {
                        "to": bad_target,
                        "questions": [question("Bad", "Invalid target?", &["A", "B"])]
                    }
                }
            })
        )
        .unwrap();
    }
    mcp1_in.flush().unwrap();
    let deadline = Instant::now() + LIMIT;
    let mut got = Vec::new();
    while got.len() < 2 {
        if let Ok(v) = rx1.try_recv() {
            got.push(v);
            continue;
        }
        assert!(Instant::now() < deadline, "MCP invalid-to replies missing");
        window.harness.take_wake(Duration::from_millis(10));
        window.harness.draw();
    }
    let mut ids: Vec<i64> = got
        .iter()
        .map(|reply| reply["id"].as_i64().expect("reply id"))
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![2, 3],
        "expected exactly one reply each for invalid-to IDs 2 and 3: {got:?}"
    );
    for reply in got {
        assert_eq!(
            reply["result"]["isError"],
            json!(true),
            "invalid to must return isError=true: {reply}"
        );
    }
    assert!(
        rx1.try_recv().is_err(),
        "invalid-to requests must not produce duplicate replies"
    );
    assert!(!window.has("ask-panel"));
    drop(mcp1_in);
    let _ = mcp1.wait();

    // 2. Front CLI q1 + queued CLI timeout q2 + queued MCP cancel q3 + queued CLI q4.
    let q1 = w1.ask(&[], &call(&[question("Q1", "Front q1?", &["A", "B"])]));
    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("q1 shown", |w| w.texts().contains("Front q1?"));
    let q2 = w2.ask(
        &["--timeout", "1"],
        &call(&[question("Q2", "Timeout q2?", &["C", "D"])]),
    );
    let mut mcp3 = w3.mcp();
    let mut mcp3_in = mcp3.stdin.take().unwrap();
    let mcp3_out = mcp3.stdout.take().unwrap();
    let (tx3, rx3) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(mcp3_out).lines().map_while(Result::ok) {
            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                if val["id"] == 9 {
                    let _ = tx3.send(val);
                }
            }
        }
    });
    writeln!(
        mcp3_in,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})
    )
    .unwrap();
    writeln!(
        mcp3_in,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "rusterm_ask_user",
                "arguments": {
                    "questions": [question("Q3", "Cancelled MCP q3?", &["E", "F"])]
                }
            }
        })
    )
    .unwrap();
    mcp3_in.flush().unwrap();
    window.until("q3 queued", |w| w.texts().contains("Pending 1 / 3"));
    let q4 = w2.ask(&[], &call(&[question("Q4", "Survivor q4?", &["G", "H"])]));
    window.until("q4 queued", |w| w.texts().contains("Pending 1 / 4"));

    // q2 times out cleanly while queued; cancel MCP q3.
    let (code, out, err) = window.end_of(q2);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({ "result": "not_answered", "reason": "timeout" })
    );
    writeln!(
        mcp3_in,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":9}})
    )
    .unwrap();
    mcp3_in.flush().unwrap();
    window.until("queue dropped to 2", |w| {
        w.texts().contains("Pending 1 / 2")
    });

    // Front q1 stays immediately interactive without Cmd+J.
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_ok(),
        "front q1 must remain unlocked when queued CLI times out / MCP cancels"
    );
    window.press("ask-send");
    assert_eq!(window.answer_of(q1)["answers"][0]["chosen"], json!(["A"]));

    // Survivor q4 answers cleanly and cancelled MCP q3 produces no reply.
    let_pass(&mut window, Duration::from_millis(600));
    window.until("q4 shown", |w| w.texts().contains("Survivor q4?"));
    window.press("ask-option-1");
    window.press("ask-send");
    assert_eq!(window.answer_of(q4)["answers"][0]["chosen"], json!(["H"]));
    assert!(rx3.try_recv().is_err(), "cancelled MCP q3 must not reply");
    drop(mcp3_in);
    let _ = mcp3.wait();
}

#[test]
fn notifier_spy_privacy_store_isolation_and_native_permission_trust_passthrough() {
    let dir = std::env::temp_dir().join(format!(
        "rt-ask-privacy-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("workspaces.json");

    let spy = Arc::new(Spy::default());
    let mut window = Window::open_with(
        socket_path("no-daemon"),
        Some(store.clone()),
        Arc::clone(&spy) as Arc<dyn rusterm::notify::Notifier>,
    );
    let console = window.first_caller();
    let w1 = window.open_tab(Some("worker-1"), false);
    let w2 = window.open_tab(Some("worker-2"), false);
    let background_worker = window.open_tab(Some("background-worker"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    // Keep console hidden while focusing background-worker.
    window.focus_tab(&background_worker);
    let_pass(&mut window, Duration::from_millis(600));

    // Native permission OSC 7501 & non-AskUserQuestion hooks stay outside forwarding.
    window.rpc(
        "tab.send",
        json!({
            "session_id": w1.session,
            "text": "printf '\\033]7501;state=blocked:kind=permission:app=claude-code\\007'",
        }),
    );
    let deadline = Instant::now() + LIMIT;
    while window.rpc("tab.status", json!({ "session_id": w1.session }))["status"]
        != json!("waiting")
    {
        assert!(Instant::now() < deadline, "w1 permission state not seen");
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }
    assert!(!window.has("ask-panel") && !window.has("ask-forwarded"));

    for tool_name in ["Bash", "TrustFolder"] {
        let mut cmd = Command::new(BIN);
        cmd.alone();
        w1.environment(&mut cmd);
        let child = start(
            cmd.args(["ask-hook", "claude", "--timeout", "1"]),
            &json!({"tool_name": tool_name, "tool_input": {}}).to_string(),
        );
        let (code, out, err) = window.end_of(child);
        assert_eq!(code, 0, "{tool_name}: {err}");
        assert!(
            out.trim().is_empty(),
            "{tool_name} hook must stay empty: {out}"
        );
    }
    assert!(!window.has("ask-panel") && !window.has("ask-forwarded"));

    // Clear prior OSC notification; test forwarded ask notification privacy & deduplication.
    spy.0.lock().unwrap().clear();
    let_pass(&mut window, Duration::from_millis(600));
    let mut q1 = w1.ask(
        &[],
        &json!({
            "questions": [{
                "name": "Priv",
                "question": "SecretPrompt991?",
                "multiple": false,
                "options": [
                    { "label": "SecretChoice882", "description": "SecretDesc773" },
                    { "label": "Alt", "description": "Other" }
                ]
            }]
        }),
    );
    let deadline = Instant::now() + LIMIT;
    while spy.0.lock().unwrap().is_empty() {
        if Instant::now() >= deadline {
            let c_stat = window.rpc("tab.status", json!({ "session_id": console.session }));
            let w_stat = window.rpc("tab.status", json!({ "session_id": w1.session }));
            let b_stat = window.rpc(
                "tab.status",
                json!({ "session_id": background_worker.session }),
            );
            let q1_state = q1.try_wait().unwrap();
            panic!(
                "notification never sent! console={c_stat} w1={w_stat} background-worker={b_stat} q1={q1_state:?}"
            );
        }
        window.harness.take_wake(Duration::from_millis(10));
        window.harness.draw();
    }
    let q2 = w2.ask(&[], &call(&[question("Q2", "Second secret?", &["X", "Y"])]));
    let_pass(&mut window, Duration::from_millis(300));
    {
        let notes = spy.0.lock().unwrap();
        assert_eq!(
            notes.len(),
            1,
            "forwarded ask must send exactly 1 notification (no duplicate for origin or queued q2): {notes:?}"
        );
        assert!(
            notes[0].title.ends_with("needs an answer"),
            "unexpected notification title: {:?}",
            notes[0]
        );
        assert_eq!(
            notes[0].body, "A question is waiting in the window",
            "unexpected notification body: {:?}",
            notes[0]
        );
        let combined = format!("{} {}", notes[0].title, notes[0].body);
        assert!(
            !combined.contains("SecretPrompt991")
                && !combined.contains("SecretChoice882")
                && !combined.contains("SecretDesc773"),
            "notification leaked Q/A text: {combined}"
        );
    }

    // Check workspaces.json while questions are waiting: keeps console_tab_id, no waiting/Q/A state.
    let deadline = Instant::now() + LIMIT;
    let raw_waiting = loop {
        if let Ok(raw) = std::fs::read_to_string(&store) {
            if raw.contains(&console.tab_id) {
                break raw;
            }
        }
        assert!(
            Instant::now() < deadline,
            "workspaces.json missing console_tab_id"
        );
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    };
    assert!(raw_waiting.contains("\"console_tab_id\""));
    for forbidden in [
        "SecretPrompt991",
        "SecretChoice882",
        "SecretDesc773",
        "\"asking\"",
        "\"forwarded_waiting\"",
    ] {
        assert!(
            !raw_waiting.contains(forbidden),
            "workspaces.json leaked {forbidden}: {raw_waiting}"
        );
    }
    // Console (tab 0) and ask-only origin worker-2 (tab 2) must not persist any waiting status.
    // (worker-1 carries `last_status: "waiting"` solely from its native OSC 7501 permission report.)
    let saved_waiting: Value = serde_json::from_str(&raw_waiting).unwrap();
    let saved_tabs = saved_waiting["workspaces"][0]["tabs"].as_array().unwrap();
    assert!(
        saved_tabs[0].get("last_status").is_none(),
        "console tab must not persist ask waiting status: {}",
        saved_tabs[0]
    );
    assert!(
        saved_tabs[2].get("last_status").is_none(),
        "ask-only worker-2 tab must not persist forwarded waiting status: {}",
        saved_tabs[2]
    );

    // Answer both with custom text; verify neither workspaces.json nor msg.history leaks Q/A.
    window.focus_tab(&console);
    window.open_questions();
    window.shows("ask-panel");
    window.write_own("SecretOwn664");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(q1)["answers"][0]["own"],
        json!("SecretOwn664")
    );
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(q2);

    // Force a post-answer persistence flush via an unrelated rename marker before reading store.
    window.rpc(
        "tab.rename",
        json!({ "session_id": background_worker.session, "session_name": "post-answer-marker" }),
    );
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Ok(raw) = std::fs::read_to_string(&store) {
            if raw.contains("post-answer-marker") {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "workspaces.json did not flush post-answer rename marker"
        );
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }
    let raw_after = std::fs::read_to_string(&store)
        .expect("workspaces.json must be readable after post-answer rename marker");
    assert!(
        raw_after.contains("post-answer-marker"),
        "expected post-answer rename marker in store: {raw_after}"
    );
    let hist = window.rpc("msg.history", json!({})).to_string();
    for forbidden in [
        "SecretPrompt991",
        "SecretChoice882",
        "SecretDesc773",
        "SecretOwn664",
        "\"asking\"",
        "\"forwarded_waiting\"",
    ] {
        assert!(
            !raw_after.contains(forbidden),
            "store leaked {forbidden}: {raw_after}"
        );
    }
    for secret in [
        "SecretPrompt991",
        "SecretChoice882",
        "SecretDesc773",
        "SecretOwn664",
    ] {
        assert!(
            !hist.contains(secret),
            "msg.history leaked {secret}: {hist}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn console_close_without_force_and_reopen_reusing_session_id_clears_cancel_lock_and_daemon_panel() {
    let (daemon, daemon_socket, asking) = daemon_that_hears("reopen-cancel-lock");
    let mut window = Window::on(daemon_socket);
    let console = window.first_caller();
    let worker_a = window.open_tab(Some("worker-a"), false);
    let worker_b = window.open_tab(Some("worker-b"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");
    hears(&mut window, &asking, &[]);

    // Part A: Last forwarded question cancels on console -> cancel lock -> normal tab.close -> reopen.
    let mut q1 = worker_a.ask(
        &[],
        &call(&[question("Q1", "Reopen check one?", &["Yes", "No"])]),
    );
    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    hears(&mut window, &asking, &[console.session, worker_a.session]);

    let _ = q1.kill();
    let _ = q1.wait();
    window.shows("ask-notice");
    hears(&mut window, &asking, &[console.session]);

    window.rpc("tab.close", json!({ "session_id": console.session }));
    hears(&mut window, &asking, &[]);

    let reopened = window.rpc("tab.reopen", json!({}));
    assert_eq!(reopened["revived_live"], json!(true), "{reopened}");
    assert_eq!(
        reopened["session_id"].as_u64(),
        Some(console.session),
        "{reopened}"
    );
    window.focus_tab(&console);
    assert!(
        !window.has("ask-notice"),
        "reopened console must not retain stale cancel notice"
    );

    let q2 = worker_a.ask(
        &[],
        &call(&[question("Q2", "After reopen?", &["Yes", "No"])]),
    );
    // Inspector is already open on Questions here, so wait for Q2's prompt directly.
    window.until("q2 shown after reopen", |w| {
        w.has("ask-panel") && w.texts().contains("After reopen?")
    });
    assert!(
        !window.has("ask-notice"),
        "new question after reopen must not be covered by stale cancel notice"
    );
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q2)["result"], json!("answered"));

    // Part B: Cancel front q3 while q4 waits behind it, then normal-close console.
    // Closed console must leave daemon asking list while worker_b keeps its returned panel.
    let mut q3 = worker_a.ask(
        &[],
        &call(&[question("Q3", "Front cancel?", &["Yes", "No"])]),
    );
    window.focus_tab(&console);
    window.open_questions();
    window.shows("ask-panel");
    let q4 = worker_b.ask(
        &[],
        &call(&[question("Q4", "Queued survivor?", &["Yes", "No"])]),
    );
    window.shows("ask-queue-next");

    let _ = q3.kill();
    let _ = q3.wait();
    window.shows("ask-notice");
    hears(&mut window, &asking, &[console.session, worker_b.session]);

    window.rpc("tab.close", json!({ "session_id": console.session }));
    hears(&mut window, &asking, &[worker_b.session]);

    window.focus_tab(&worker_b);
    window.open_questions();
    window.shows("ask-returned");
    window.shows("ask-panel");
    let_pass(&mut window, Duration::from_millis(600));
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(q4)["result"], json!("answered"));

    drop(daemon);
}

#[test]
fn workspace_close_and_process_exit_end_questions_without_stale_answer_or_daemon_leak() {
    let (daemon, daemon_socket, asking) = daemon_that_hears("ws-close-exit");
    let mut window = Window::on(daemon_socket);
    let console = window.first_caller();
    let worker = window.open_tab(Some("worker-exit"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");
    let _other_ws = window.open_workspace("other");
    hears(&mut window, &asking, &[]);

    // Part A: Origin process exits while question is shown with option picked on console.
    let q1 = worker.ask(
        &[],
        &call(&[question("ExitQ", "Origin exits?", &["Yes", "No"])]),
    );
    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.press("ask-option-0");
    // The shell can exit after receiving `exit\n` and before the trailing Enter
    // write finishes, closing the tab mid-send (Outcome::Unknown). Accept only
    // success or that exact uncertain outcome; all other errors still fail.
    let partial_exit = format!(
        "failed to write to terminal: the tab was closed or {} did not answer; \
         a part of the text may have arrived. Look at `{} tab read <id>` before you try again.",
        rusterm::names::DAEMON,
        rusterm::names::CLI,
    );
    match window.try_rpc(
        "tab.send",
        json!({ "session_id": worker.session, "text": "exit\n" }),
    ) {
        Ok(_) => {}
        Err(why) if why == partial_exit => {}
        Err(why) => panic!("tab.send: {why}"),
    }
    assert_eq!(
        window.answer_of(q1),
        json!({ "result": "not_answered", "reason": "tab_closed" })
    );

    // Part B: Close Workspace 0 while console has both a cancel notice and a queued worker question.
    let worker2 = window.open_tab(Some("worker-ws-close"), false);
    let q2 = worker2.ask(
        &[],
        &call(&[question("CloseQ", "Workspace closes?", &["Yes", "No"])]),
    );
    window.focus_tab(&console);
    window.shows("ask-panel");
    hears(&mut window, &asking, &[console.session, worker2.session]);

    window.harness.draw();
    let node = window
        .harness
        .runtime()
        .dom()
        .by_id("workspace-0")
        .expect("workspace-0");
    let bounds = window.harness.runtime().computed().expect("layout").nodes[node.index()].bounds;
    window
        .harness
        .runtime_mut()
        .dispatch(Event::SecondaryDown {
            x: bounds.x + bounds.width * 0.5,
            y: bounds.y + bounds.height * 0.5,
        })
        .expect("right click workspace-0");
    window.harness.draw();
    window.harness.draw();
    window.press("workspace-menu-close");
    if window.has("close-workspace-dialog") {
        window.press("close-workspace-dialog-confirm");
    }
    assert_eq!(
        window.answer_of(q2),
        json!({ "result": "not_answered", "reason": "tab_closed" })
    );
    hears(&mut window, &asking, &[]);

    drop(daemon);
}

#[test]
fn forwarded_origin_preserves_independent_permission_and_auth_waiting_visibility_cmd_j_inspector_and_counts(
) {
    let mut window = Window::open();
    let console = window.first_caller();
    let worker_perm = window.open_tab(Some("worker-perm"), false);
    let worker_auth = window.open_tab(Some("worker-auth"), false);
    let worker_plain = window.open_tab(Some("worker-plain"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    for (caller, seq) in [
        (
            &worker_perm,
            "printf '\\033]7501;state=blocked:kind=permission:app=claude-code\\007'",
        ),
        (
            &worker_auth,
            "printf '\\033]7501;state=blocked:kind=auth:app=agy\\007'",
        ),
        (
            &worker_plain,
            "printf '\\033]7501;state=blocked:kind=question:app=claude-code\\007'",
        ),
    ] {
        window.rpc(
            "tab.send",
            json!({ "session_id": caller.session, "text": seq }),
        );
        let deadline = Instant::now() + LIMIT;
        while window.status(caller) != "waiting" {
            assert!(
                Instant::now() < deadline,
                "worker {} did not reach waiting",
                caller.session
            );
            window.harness.take_wake(Duration::from_millis(20));
            window.harness.draw();
        }
    }

    let q_perm = worker_perm.ask(&[], &call(&[question("P", "Perm ask?", &["Yes", "No"])]));
    window.focus_tab(&console);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.until("q_perm front on console", |w| {
        w.has("ask-panel") && w.texts().contains("Perm ask?")
    });
    let q_auth = worker_auth.ask(&[], &call(&[question("A", "Auth ask?", &["Yes", "No"])]));
    window.until("q_auth queued second on console", |w| {
        w.texts().contains("Pending 1 / 2")
    });
    let q_plain = worker_plain.ask(&[], &call(&[question("Q", "Plain ask?", &["Yes", "No"])]));
    window.until("all 3 queued on console", |w| {
        w.texts().contains("Pending 1 / 3")
    });

    let ws_list = window.rpc("workspace.list", json!({}));
    assert_eq!(
        ws_list["workspaces"][0]["waiting"],
        json!(3),
        "console + permission + auth must count as 3 waiting: {ws_list}"
    );
    assert!(
        window.texts().contains("3 waiting"),
        "top bar must show 3 waiting:\n{}",
        window.texts()
    );
    assert_eq!(window.status(&console), "waiting");
    assert_eq!(window.status(&worker_perm), "waiting");
    assert_eq!(window.status(&worker_auth), "waiting");
    assert_eq!(window.status(&worker_plain), "running");

    // Inspector is already open on Questions from q_perm above; keep it open
    // (pressing inspector-toggle-btn blindly would toggle it closed).
    window.open_questions();

    window.focus_tab(&worker_perm);
    window.shows("inspector-status");
    window.shows("ask-forwarded");
    let perm_id = window
        .harness
        .runtime()
        .dom()
        .by_id("inspector-status")
        .unwrap();
    assert_eq!(
        window.harness.runtime().snapshot().dom.nodes[perm_id.index()].name(),
        "Waiting for permission"
    );

    window.focus_tab(&worker_auth);
    window.shows("inspector-status");
    window.shows("ask-forwarded");
    let auth_id = window
        .harness
        .runtime()
        .dom()
        .by_id("inspector-status")
        .unwrap();
    assert_eq!(
        window.harness.runtime().snapshot().dom.nodes[auth_id.index()].name(),
        "Waiting for sign-in"
    );

    window.focus_tab(&worker_plain);
    window.shows("inspector-status");
    window.shows("ask-forwarded");
    let plain_id = window
        .harness
        .runtime()
        .dom()
        .by_id("inspector-status")
        .unwrap();
    assert_eq!(
        window.harness.runtime().snapshot().dom.nodes[plain_id.index()].name(),
        "Running"
    );

    // Cmd+J cycles console -> worker_perm -> worker_auth -> console (skipping worker_plain).
    window.key(Key::Character("j".into()), cmd_j());
    assert_eq!(
        window.rpc("tab.status", json!({ "session_id": console.session }))["active"],
        json!(true)
    );
    window.key(Key::Character("j".into()), cmd_j());
    assert_eq!(
        window.rpc("tab.status", json!({ "session_id": worker_perm.session }))["active"],
        json!(true)
    );
    window.key(Key::Character("j".into()), cmd_j());
    assert_eq!(
        window.rpc("tab.status", json!({ "session_id": worker_auth.session }))["active"],
        json!(true)
    );
    window.key(Key::Character("j".into()), cmd_j());
    assert_eq!(
        window.rpc("tab.status", json!({ "session_id": console.session }))["active"],
        json!(true)
    );

    // Answer all 3 queued questions on console.
    for q in [q_perm, q_auth, q_plain] {
        window.shows("ask-panel");
        window.press("ask-option-0");
        window.press("ask-send");
        assert_eq!(window.answer_of(q)["result"], json!("answered"));
        let_pass(&mut window, Duration::from_millis(600));
    }
}

#[test]
fn console_ask_first_and_stop_route_only_to_asking_worker_and_advance_queue() {
    let mut window = Window::open();
    let _console = window.first_caller();
    let w1 = window.open_tab(Some("auth-worker"), false);
    let w2 = window.open_tab(Some("worker-2"), false);
    window.open_tab_menu(0);
    window.press("tab-menu-console");

    let q1 = w1.ask(
        &[],
        &call(&[question("Auth", "Auth method?", &["OAuth", "Key"])]),
    );
    window.open_questions();
    window.until("q1", |w| w.texts().contains("Auth method?"));
    let q2 = w2.ask(
        &[],
        &call(&[question("Bill", "Invoice format?", &["PDF", "CSV"])]),
    );
    window.until("q2", |w| w.texts().contains("Pending 1 / 2"));

    // Ask the agent first on worker 1: only w1 gets asked_back, w2 stays queued.
    window.press("ask-first");
    window.press("ask-back-input");
    window
        .harness
        .runtime_mut()
        .dispatch(Event::Text("OAuth with PKCE?".into()))
        .expect("set text");
    window.harness.draw();
    window.press("ask-back-send");
    assert_eq!(
        window.answer_of(q1),
        json!({
            "result": "asked_back",
            "message": "OAuth with PKCE?",
            "next": "The user has not decided yet. Answer this in a few sentences, then ask again with the same tool. This is no answer and no approval."
        })
    );
    window.until("q2 promoted", |w| w.texts().contains("Invoice format?"));
    assert!(window.texts().contains("Pending 1 / 1"));

    // Close -> Tell it to stop on worker 2: only w2 gets stopped.
    window.press("ask-close");
    window.shows("ask-stop-confirm");
    window.press("ask-stop-confirm");
    assert_eq!(
        window.answer_of(q2),
        json!({
            "result": "not_answered",
            "reason": "stopped",
            "next": "The user closed the question and wants you to stop. Do not decide by yourself, do not go on with other work, do not ask the question again (not even in plain text), and do not list or offer the options again. Reply with one short sentence saying you stopped and are waiting for the next message, then end your turn."
        })
    );
}
