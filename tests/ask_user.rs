//! A question of an agent in the window (#466): the two ways in, the panel
//! below the terminal, and what the caller gets back.

#[path = "support/home.rs"]
mod home;

use rusterm::notify::{Notification, Notifier};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::cli::send_request;
use rusterm::daemon::{DaemonEvent, DaemonServer};
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface_app::{Key, KeyPress, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const LIMIT: Duration = Duration::from_secs(20);

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn socket_path(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(format!(
        "/tmp/rt-ask-{label}-{}-{n}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

/// The tab that asks, as its environment names it.
#[derive(Clone)]
struct Caller {
    socket: PathBuf,
    session: u64,
    profile: String,
}

struct Window {
    harness: Harness,
    socket: PathBuf,
    clipboard: Clipboard,
}

impl Window {
    fn open() -> Self {
        Self::telling(Arc::new(rusterm::notify::NoopNotifier))
    }

    fn open_with_clock(clock: Arc<Mutex<Instant>>) -> Self {
        Self::on_with_clock(
            Arc::new(rusterm::notify::NoopNotifier),
            socket_path("no-daemon"),
            Some(clock),
        )
    }

    /// A window that tells `notifier` what it would tell macOS.
    fn telling(notifier: Arc<dyn Notifier>) -> Self {
        // No `rustermd` listens there, so the shells run in this process.
        Self::on(notifier, socket_path("no-daemon"))
    }

    /// A window whose `rustermd` is the one at `daemon`.
    fn on(notifier: Arc<dyn Notifier>, daemon: PathBuf) -> Self {
        Self::on_with_clock(notifier, daemon, None)
    }

    fn on_with_clock(
        notifier: Arc<dyn Notifier>,
        daemon: PathBuf,
        clock: Option<Arc<Mutex<Instant>>>,
    ) -> Self {
        let socket = socket_path("window");
        let for_app = socket.clone();
        let clipboard = Clipboard::memory();
        let held = clipboard.clone();
        let harness = Harness::open(1200., 800., move |wake| {
            rusterm::sign_in_env_of_the_next_window(vec![], Duration::from_secs(1));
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
                held.clone(),
                None,
                Arc::clone(&notifier),
                daemon.clone(),
                Some(for_app.clone()),
            )
        });
        Self {
            harness,
            socket,
            clipboard,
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
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    /// The tab that is shown.
    fn caller(&mut self) -> Caller {
        let deadline = Instant::now() + LIMIT;
        loop {
            let tabs = self.rpc("tab.list", json!({}));
            let tab = &tabs["tabs"][0];
            if let Some(session) = tab["session_id"].as_u64() {
                return Caller {
                    socket: self.socket.clone(),
                    session,
                    profile: tab["profile_id"].as_str().expect("a profile").to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "the first shell did not start");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    /// A second tab, which is not shown.
    fn hidden_caller(&mut self) -> Caller {
        let shown = self.caller();
        self.rpc("tab.open", json!({"focus": false}));
        let deadline = Instant::now() + LIMIT;
        loop {
            let tabs = self.rpc("tab.list", json!({}));
            let tabs = tabs["tabs"].as_array().expect("tabs");
            let other = tabs
                .iter()
                .filter_map(|tab| tab["session_id"].as_u64())
                .find(|&session| session != shown.session);
            if let Some(session) = other {
                return Caller { session, ..shown };
            }
            assert!(Instant::now() < deadline, "no second shell");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    /// The sessions of the tabs, in the order of the tab bar.
    fn order(&mut self) -> Vec<u64> {
        let tabs = self.rpc("tab.list", json!({}));
        let tabs = tabs["tabs"].as_array().expect("tabs");
        tabs.iter()
            .filter_map(|tab| tab["session_id"].as_u64())
            .collect()
    }

    fn status(&mut self, caller: &Caller) -> Value {
        self.rpc("tab.status", json!({"session_id": caller.session}))["status"].clone()
    }

    fn screen(&mut self, caller: &Caller) -> String {
        let read = self.rpc(
            "tab.read",
            json!({"session_id": caller.session, "lines": 200}),
        );
        read["text"].as_str().unwrap_or_default().to_owned()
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
        self.until(id, |window| window.has(id));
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
        self.until(&format!("{id} stays"), |window| !window.has(id));
    }

    fn press(&mut self, id: &str) {
        self.shows(id);
        // A question that took the place of another one takes no click for a
        // moment.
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
        // As the app: a chord with Command is a shortcut of the window.
        let runtime = self.harness.runtime_mut();
        if modifiers.meta {
            assert!(runtime.shortcut(&press).expect("the shortcut is taken"));
        } else {
            runtime.key(&press).expect("the key is taken");
        }
        // The window gives the keyboard with its next wake.
        self.harness.settle(Duration::from_millis(50), LIMIT);
        self.harness.draw();
    }

    fn focused(&self) -> Option<String> {
        self.harness.runtime().focused().map(str::to_owned)
    }

    /// The output of `asked`, which the window has to draw for.
    fn end_of(&mut self, mut asked: Child) -> (i32, String, String) {
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = asked.try_wait().expect("the command") {
                break status;
            }
            assert!(Instant::now() < deadline, "the command did not end");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        };
        let mut out = String::new();
        let mut err = String::new();
        asked
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        asked
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (status.code().unwrap_or(-1), out, err)
    }

    fn answer_of(&mut self, asked: Child) -> Value {
        let (code, out, err) = self.end_of(asked);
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

    /// `rusterm ask` with `question` on stdin.
    fn ask(&self, args: &[&str], question: &Value) -> Child {
        let mut command = Command::new(BIN);
        command.alone();
        self.environment(&mut command);
        start(command.arg("ask").args(args), &question.to_string())
    }
}

fn start(command: &mut Command, input: &str) -> Child {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rusterm starts");
    // A command that refuses its arguments does not read.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child
}

fn option(label: &str) -> Value {
    json!({"label": label, "description": format!("About {label}.")})
}

fn question(name: &str, text: &str, labels: &[&str]) -> Value {
    json!({
        "name": name,
        "question": text,
        "options": labels.iter().map(|label| option(label)).collect::<Vec<_>>(),
    })
}

fn call(questions: &[Value]) -> Value {
    json!({ "questions": questions })
}

fn login() -> Value {
    call(&[question("Login", "Which sign-in?", &["Google", "Email"])])
}

fn answered(answers: Value) -> Value {
    json!({"result": "answered", "answers": answers})
}

fn not_answered(reason: &str) -> Value {
    json!({"result": "not_answered", "reason": reason})
}

#[test]
fn a_click_picks_and_only_the_button_sends() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());

    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let texts = window.texts();
    for text in ["Which sign-in?", "Google", "About Email."] {
        assert!(texts.contains(text), "{text}: {texts}");
    }
    window.press("ask-option-1");
    assert!(window.has("ask-panel"), "a pick does not send");
    window.press("ask-send");

    let answer = window.answer_of(asked);
    assert_eq!(
        answer,
        answered(json!([{"name": "Login", "chosen": ["Email"], "own": null}]))
    );
    window.gone("ask-panel");
    // #539 Rule 5: once no question waits, Questions returns to folded state.
    window.open_questions();
    assert!(window.texts().contains("Answered: Email"));
    let screen = window.screen(&caller);
    assert!(!screen.contains("Email"), "nothing is typed: {screen}");
}

#[test]
fn a_question_does_not_take_the_keyboard_and_command_j_goes_to_it() {
    let mut window = Window::open();
    let caller = window.caller();
    window.harness.draw();
    let terminal = window.focused();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    assert!(
        !window.has("ask-panel"),
        "collapsed Inspector keeps question hidden"
    );
    assert_eq!(window.focused(), terminal, "the keyboard stays");

    let command = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    window.key(Key::Character("j".into()), command);
    window.shows("ask-panel");
    let on_question = window.focused().expect("something has the keyboard");
    assert!(on_question.starts_with("ask-"), "{on_question}");

    window.key(Key::Escape, Modifiers::default());
    assert_eq!(window.focused(), terminal, "Esc gives it back");
    window.key(Key::Character("j".into()), command);

    window.key(Key::Character("2".into()), Modifiers::default());
    // Single-choice number key focuses the option; Enter picks and focuses Answer
    // for explicit final confirmation on a single-question call.
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    window.key(Key::Enter, Modifiers::default());
    assert!(
        window.has("ask-panel"),
        "single question confirms explicitly"
    );
    assert_eq!(window.focused().as_deref(), Some("ask-send"));
    let_pass(&mut window, Duration::from_millis(250));
    window.key(Key::Enter, Modifiers::default());
    let answer = window.answer_of(asked);
    assert_eq!(answer["answers"][0]["chosen"], json!(["Email"]));
    window.gone("ask-panel");
    assert_eq!(window.focused(), terminal);
}

#[test]
fn several_questions_are_listed_and_sent_together() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut notices = question("Notices", "What to tell?", &["Paid", "Sent", "Cheaper"]);
    notices["multiple"] = json!(true);
    let when = question("When", "When to start?", &["Monday", "Friday"]);
    let asked = caller.ask(
        &[],
        &call(&[
            question("Login", "Which sign-in?", &["Google", "Email"]),
            notices,
            when,
        ]),
    );

    window.shows("inspector-waiting-dot");
    window.open_questions();
    // Single-choice Q1 advances directly on click without an extra Next click.
    window.press("ask-option-0");
    window.shows("ask-tab-1");
    assert!(window.texts().contains("What to tell?"));
    window.press("ask-option-0");
    window.press("ask-option-2");
    window.press("ask-option-1");
    window.press("ask-option-2");
    window.press("ask-back");
    assert!(window.texts().contains("Which sign-in?"));
    // Updating Q1 single-choice advances straight back to Q2 (preserving Q2 picks).
    window.press("ask-option-1");
    assert!(window.texts().contains("What to tell?"));
    window.press("ask-send");
    // Q3 single-choice advances directly to the review list.
    window.press("ask-option-0");

    // All answers once more. A click on one changes it and returns to review.
    window.shows("ask-row-2");
    assert!(window.texts().contains("Send these 3 answers?"));
    assert!(window.texts().contains("Paid, Sent"));
    window.press("ask-row-2");
    window.press("ask-option-1");
    window.shows("ask-row-2");
    window.press("ask-send");

    let answer = window.answer_of(asked);
    assert_eq!(
        answer,
        answered(json!([
            {"name": "Login", "chosen": ["Email"], "own": null},
            {"name": "Notices", "chosen": ["Paid", "Sent"], "own": null},
            {"name": "When", "chosen": ["Friday"], "own": null},
        ]))
    );
}

fn write_own(window: &mut Window, text: &str) {
    window.press("ask-own");
    window
        .harness
        .runtime_mut()
        .dispatch(surface_app::Event::Text(text.into()))
        .expect("the text is taken");
    window.harness.draw();
}

#[test]
fn an_own_answer_takes_the_place_of_one_choice_and_joins_several() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.press("ask-option-0");
    write_own(&mut window, "先不要登入");
    window.key(Key::Enter, Modifiers::default());
    let answer = window.answer_of(asked);
    assert_eq!(
        answer["answers"][0],
        json!({"name": "Login", "chosen": [], "own": "先不要登入"})
    );

    let mut several = login();
    several["questions"][0]["multiple"] = json!(true);
    let asked = caller.ask(&[], &several);
    window.press("ask-option-0");
    write_own(&mut window, "and a key");
    window.press("ask-send");
    let answer = window.answer_of(asked);
    assert_eq!(
        answer["answers"][0],
        json!({"name": "Login", "chosen": ["Google"], "own": "and a key"})
    );
}

/// An input method: what it composes is not the answer until it is committed.
#[test]
fn an_input_method_writes_the_own_answer() {
    use surface_app::{Event, ImeEvent};

    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.press("ask-own");
    let mut ime = |event| {
        window
            .harness
            .runtime_mut()
            .dispatch(Event::Ime(event))
            .expect("the input method is heard");
        window.harness.draw();
    };
    ime(ImeEvent::Preedit {
        text: "ㄇㄚ".to_owned(),
        selection: None,
    });
    ime(ImeEvent::Commit("用郵件".to_owned()));
    window.press("ask-send");
    assert_eq!(window.answer_of(asked)["answers"][0]["own"], "用郵件");
}

#[test]
fn a_closed_question_is_not_answered() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.press("ask-close");
    window.press("ask-stop-confirm");
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "not_answered", "reason": "stopped", "next": STOPPED_NEXT})
    );
    window.gone("ask-panel");
    assert!(!window.has("ask-notice"));
}

#[test]
fn a_folded_question_still_waits() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.press("ask-fold");
    window.shows("ask-open");
    assert!(!window.has("ask-option-0"));
    window.press("ask-open");
    window.press("ask-option-0");
    window.press("ask-send");
    assert_eq!(window.answer_of(asked)["result"], "answered");
}

#[test]
fn a_tab_with_a_question_waits_for_the_user() {
    let mut window = Window::open();
    let caller = window.caller();
    let before = window.status(&caller);
    assert_ne!(before, "waiting");
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    assert_eq!(window.status(&caller), "waiting");
    assert!(window.texts().contains("Next waiting, and its question"));
    let inspector = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    window.key(Key::Character("i".into()), inspector);
    window.until("the Inspector", |w| {
        w.texts().contains("Waiting for your answer")
    });
    let tabs = window.rpc("tab.list", json!({}));
    assert_eq!(tabs["tabs"][0]["status"], "waiting");
    // Output does not change that.
    window.rpc(
        "tab.send",
        json!({"session_id": caller.session, "text": "echo more"}),
    );
    window.open_questions();
    window.until("output", |w| w.has("ask-panel"));
    assert_eq!(window.status(&caller), "waiting");
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
    assert_eq!(window.status(&caller), before);
}

#[test]
fn a_caller_that_ends_takes_its_question_with_it() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    asked.kill().unwrap();
    asked.wait().unwrap();
    window.gone("ask-panel");
    window.shows("ask-notice");
    assert!(window.texts().contains("Nothing was sent."));
    assert!(window.has("ask-notice-copy"));
    assert_ne!(window.status(&caller), "waiting");
    window.press("ask-notice-dismiss");
    window.gone("ask-notice");
}

#[test]
fn the_time_of_the_caller_ends_the_question() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&["--timeout", "3"], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    assert_eq!(window.answer_of(asked), not_answered("timeout"));
    window.shows("ask-notice");
    window.gone("ask-panel");
}

#[test]
fn a_closed_tab_ends_its_question() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.rpc(
        "tab.close",
        json!({"session_id": caller.session, "force": true}),
    );
    assert_eq!(window.answer_of(asked), not_answered("tab_closed"));
}

#[test]
fn calls_of_one_tab_follow_each_other_and_only_four_wait() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut asked = Vec::new();
    for n in 1..=4 {
        let text = format!("Number {n}?");
        asked.push(caller.ask(&[], &call(&[question("N", &text, &["Yes", "No"])])));
        if n == 1 {
            window.shows("inspector-waiting-dot");
            window.open_questions();
        }
        // Each has arrived before the next one starts.
        window.until("the call", |w| w.has("ask-panel"));
        thread::sleep(Duration::from_millis(200));
        window.harness.take_wake(Duration::from_millis(100));
    }
    let fifth = caller.ask(&[], &login());
    let (code, _, err) = window.end_of(fifth);
    assert_eq!(code, 1);
    assert!(err.contains("4"), "{err}");

    for (n, asked) in asked.into_iter().enumerate() {
        let text = format!("Number {}?", n + 1);
        window.until(&text, |w| w.texts().contains(&text));
        window.press("ask-option-0");
        window.press("ask-send");
        assert_eq!(window.answer_of(asked)["result"], "answered");
    }
}

/// The terminal gets smaller once, and once larger again.
#[test]
fn the_panel_changes_the_size_of_the_terminal_once() {
    let mut window = Window::open();
    let caller = window.caller();
    window.rpc(
        "tab.send",
        json!({
            "session_id": caller.session,
            "text": "sh -c 'trap \"echo SIZE-CHANGED\" WINCH; echo ready; while :; do sleep 1; done'",
        }),
    );
    let changes = |screen: &str| {
        screen
            .lines()
            .filter(|l| l.trim() == "SIZE-CHANGED")
            .count()
    };
    let wait = |window: &mut Window, caller: &Caller, want: usize| {
        let deadline = Instant::now() + LIMIT;
        while changes(&window.screen(caller)) < want {
            assert!(Instant::now() < deadline, "{}", window.screen(caller));
            window.harness.take_wake(Duration::from_millis(50));
            window.harness.draw();
        }
        // None follows.
        for _ in 0..30 {
            window.harness.take_wake(Duration::from_millis(50));
            window.harness.draw();
        }
        assert_eq!(changes(&window.screen(caller)), want);
    };
    window.until("the loop", |_| true);
    let deadline = Instant::now() + LIMIT;
    while !window.screen(&caller).lines().any(|l| l.trim() == "ready") {
        assert!(Instant::now() < deadline);
        window.harness.take_wake(Duration::from_millis(50));
    }
    wait(&mut window, &caller, 0);
    // Open the docked Inspector first (Overview on wide window). Opening the
    // 320 px docked pane itself narrows the terminal once (1 WINCH). Settle that
    // baseline first, then asking, viewing Questions, and answering must trigger
    // zero additional terminal WINCH resizes (#501).
    window.press("inspector-toggle-btn");
    window.shows("inspector-pane");
    wait(&mut window, &caller, 1);
    let asked = caller.ask(&[], &login());
    // #539 Rule 5/12: Inspector is already open, so Questions pins unfolded with no dot.
    window.shows("ask-panel");
    assert!(!window.has("inspector-waiting-dot"));
    wait(&mut window, &caller, 1);
    window.shows("ask-panel");
    wait(&mut window, &caller, 1);
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
    wait(&mut window, &caller, 1);
}

#[test]
fn a_question_that_waits_costs_the_window_nothing() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.harness.settle(Duration::from_millis(500), LIMIT);
    let before = window.harness.frame().clone();
    window.harness.draw();
    assert_eq!(&before, window.harness.frame());
    asked.kill().unwrap();
    asked.wait().unwrap();
}

#[test]
fn a_program_outside_a_tab_cannot_ask() {
    let mut command = Command::new(BIN);
    command
        .alone()
        .env("RUSTERM_SOCKET", socket_path("outside"))
        .arg("ask");
    let child = start(&mut command, &login().to_string());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("tab"), "{err}");
}

#[test]
fn a_tab_that_the_window_does_not_know_cannot_ask() {
    let mut window = Window::open();
    let mut caller = window.caller();
    caller.session += 1000;
    let asked = caller.ask(&[], &login());
    let (code, _, err) = window.end_of(asked);
    assert_eq!(code, 1);
    assert!(err.contains("originating"), "{err}");
    window.harness.draw();
    assert!(!window.has("ask-panel"));
}

#[test]
fn a_question_that_breaks_a_rule_is_refused_as_a_whole() {
    let mut window = Window::open();
    let caller = window.caller();
    let ok = question("A", "Which?", &["x", "y"]);
    let with = |key: &str, value: Value| {
        let mut one = ok.clone();
        one[key] = value;
        call(&[one])
    };
    let long = "長".repeat(301);
    let cases = [
        (call(&[]), "questions"),
        (
            call(&[ok.clone(), ok.clone(), ok.clone(), ok.clone(), ok.clone()]),
            "questions",
        ),
        (with("options", json!([])), "options"),
        (with("options", json!([option("x")])), "options"),
        (
            with(
                "options",
                json!([
                    option("1"),
                    option("2"),
                    option("3"),
                    option("4"),
                    option("5")
                ]),
            ),
            "options",
        ),
        (
            with("options", json!([option("x"), option(" x ")])),
            "label",
        ),
        (
            with(
                "options",
                json!([
                    {"label": "x", "recommended": true},
                    {"label": "y", "recommended": true}
                ]),
            ),
            "recommended",
        ),
        (call(&[ok.clone(), ok.clone()]), "name"),
        (with("question", json!("bell\u{7}")), "question"),
        (with("question", json!("\u{202e}turned")), "question"),
        (with("question", json!("   ")), "question"),
        (with("question", json!(long)), "question"),
        (
            with(
                "question",
                json!("a\u{200b}\u{200b}\u{200b}\u{200b}\u{200b}\u{200b}\u{200b}\u{200b}\u{200b}"),
            ),
            "question",
        ),
        (with("name", json!("a name that is far too long")), "name"),
        (
            with("options", json!([option("x\ty"), option("y")])),
            "label",
        ),
        (with("name", json!("two\nlines")), "name"),
        (with("multiSelect", json!(true)), "multiSelect"),
    ];
    for (input, field) in cases {
        let asked = caller.ask(&[], &input);
        let (code, _, err) = window.end_of(asked);
        assert_eq!(code, 1, "{input}");
        assert!(err.contains(field), "{field}: {err} for {input}");
        window.harness.draw();
        assert!(!window.has("ask-panel"), "{input}");
    }
}

/// Agents write line breaks often, so they cost no second round.
#[test]
fn a_line_break_in_a_question_or_an_explanation_becomes_a_blank() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut input = login();
    input["questions"][0]["question"] = json!("Which\r\nsign-in?");
    input["questions"][0]["options"][0]["description"] = json!("No\tpasswords\u{2028}kept.");
    let asked = caller.ask(&[], &input);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let texts = window.texts();
    assert!(texts.contains("Which sign-in?"), "{texts}");
    assert!(texts.contains("No passwords kept."), "{texts}");
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

/// A window that reads one request and says `reply`, then closes.
fn other_window(reply: &'static str) -> PathBuf {
    let socket = socket_path("other");
    let listener = UnixListener::bind(&socket).unwrap();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        (&stream).write_all(reply.as_bytes()).unwrap();
    });
    socket
}

fn ask_at(socket: &Path, args: &[&str]) -> (Option<i32>, String) {
    let caller = Caller {
        socket: socket.to_owned(),
        session: 1,
        profile: "default".into(),
    };
    let output = caller.ask(args, &login()).wait_with_output().unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn an_older_window_is_named_at_once() {
    let socket = other_window(
        "{\"id\":1,\"ok\":false,\"error\":\"unknown method: ask.user\",\"outcome\":\"not_done\"}\n",
    );
    let (code, err) = ask_at(&socket, &[]);
    assert_eq!(code, Some(1));
    assert!(err.contains("older"), "{err}");
}

#[test]
fn a_window_that_ends_while_a_question_waits_is_an_error() {
    let socket = other_window("{\"id\":1,\"ok\":true,\"result\":{\"state\":\"waiting\"}}\n");
    let (code, err) = ask_at(&socket, &[]);
    assert_eq!(code, Some(1));
    assert!(err.contains("closed"), "{err}");
}

#[test]
fn a_window_that_does_not_take_the_question_is_an_error() {
    let socket = socket_path("silent");
    let _listener = UnixListener::bind(&socket).unwrap();
    let (code, err) = ask_at(&socket, &["--timeout", "1"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("did not"), "{err}");
}

#[test]
fn no_window_is_an_error() {
    let (code, err) = ask_at(&socket_path("nobody"), &[]);
    assert_eq!(code, Some(1));
    assert!(err.contains("not running"), "{err}");
}

/// `rusterm mcp` as a client of a tab starts it.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
}

impl Mcp {
    fn start(caller: &Caller, extra: &[(&str, &str)]) -> Self {
        let mut command = Command::new(BIN);
        command.alone().arg("mcp");
        caller.environment(&mut command);
        command.envs(extra.iter().copied());
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("rusterm mcp starts");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).expect("JSON-RPC"));
            }
        });
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("the input is open");
        writeln!(stdin, "{message}").expect("rusterm mcp reads");
    }

    /// The client goes: the input of the server ends.
    fn close(&mut self) {
        self.stdin = None;
    }

    fn next(&mut self, window: &mut Window) -> Value {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(line) = self.lines.try_recv() {
                return line;
            }
            assert!(Instant::now() < deadline, "no MCP message");
            window.harness.take_wake(Duration::from_millis(10));
            window.harness.draw();
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn tool_call(id: u64, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "rusterm_ask_user", "arguments": arguments}})
}

#[test]
fn the_tool_says_what_it_is_not_for_and_goes_with_the_integration() {
    let mut window = Window::open();
    let caller = window.caller();
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let tool = |answer: &Value| {
        let tools = answer["result"]["tools"].as_array().expect("tools");
        tools
            .iter()
            .find(|t| t["name"] == "rusterm_ask_user")
            .cloned()
    };
    let mut on = Mcp::start(&caller, &[]);
    on.send(list.clone());
    let found = tool(&on.next(&mut window)).expect("the tool");
    let description = found["description"].as_str().unwrap();
    for said in ["permission", "Do not decide", "rusterm ask"] {
        assert!(description.contains(said), "{said}: {description}");
    }
    let mut off = Mcp::start(&caller, &[("RUSTERM_AGENT_CONTEXT", "0")]);
    off.send(list);
    assert_eq!(tool(&off.next(&mut window)), None);
}

#[test]
fn the_tool_waits_for_the_answer_while_the_server_still_answers() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut mcp = Mcp::start(&caller, &[]);
    mcp.send(tool_call(7, login()));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    mcp.send(json!({"jsonrpc": "2.0", "id": 8, "method": "ping"}));
    assert_eq!(mcp.next(&mut window)["id"], 8);
    window.press("ask-option-0");
    window.press("ask-send");
    let done = mcp.next(&mut window);
    assert_eq!(done["id"], 7);
    assert_eq!(done["result"]["isError"], false, "{done}");
    let text = done["result"]["content"][0]["text"].as_str().unwrap();
    let answer: Value = serde_json::from_str(text).unwrap();
    assert_eq!(answer["answers"][0]["chosen"], json!(["Google"]));
}

#[test]
fn a_cancelled_call_and_a_closed_input_take_the_question_away() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut mcp = Mcp::start(&caller, &[]);
    mcp.send(tool_call(7, login()));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    mcp.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 7}}),
    );
    window.gone("ask-panel");
    window.shows("ask-notice");
    // A cancelled call gets no answer.
    mcp.send(json!({"jsonrpc": "2.0", "id": 8, "method": "ping"}));
    assert_eq!(mcp.next(&mut window)["id"], 8);

    // A server whose input closes takes its question with it.
    window.press("ask-notice-dismiss");
    mcp.send(tool_call(9, login()));
    window.until("second MCP question", |w| {
        w.has("ask-panel") && w.texts().contains("Which sign-in?")
    });
    mcp.close();
    window.gone("ask-panel");
    window.shows("ask-notice");
}

fn command_j() -> Modifiers {
    Modifiers {
        meta: true,
        ..Modifiers::default()
    }
}

/// Draws for `time`, as the app does while nothing happens.
fn let_pass(window: &mut Window, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }
}

/// Two calls of one tab, the first one shown.
fn two_calls(window: &mut Window, caller: &Caller) -> (Child, Child) {
    let first = caller.ask(&[], &call(&[question("A", "Keep it?", &["Keep", "Move"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let second = caller.ask(
        &[],
        &call(&[question("B", "And the old one?", &["Delete", "Stay"])]),
    );
    let_pass(window, Duration::from_millis(600));
    assert!(window.texts().contains("Keep it?"));
    (first, second)
}

/// The keys of a user who means the question that has just gone.
fn answer_late(window: &mut Window) {
    window.key(Key::Character("1".into()), Modifiers::default());
    window.key(Key::Enter, Modifiers::default());
}

/// Types `text` into what has the keyboard.
fn types(window: &mut Window, text: &str) {
    window
        .harness
        .runtime_mut()
        .dispatch(surface_app::Event::Text(text.into()))
        .expect("the text is taken");
    window.harness.draw();
}

#[test]
fn a_replaced_question_gets_no_key_and_no_click_that_was_meant_for_the_other() {
    let mut window = Window::open();
    let caller = window.caller();
    window.harness.draw();
    let terminal = window.focused();
    let (mut first, mut second) = two_calls(&mut window, &caller);
    window.until("the prompt", |w| w.has("ask-panel"));
    let screen = window.screen(&caller);
    window.key(Key::Character("j".into()), command_j());
    assert!(window
        .focused()
        .unwrap_or_default()
        .starts_with("ask-option"));

    first.kill().unwrap();
    first.wait().unwrap();
    window.until("the next question", |w| {
        w.texts().contains("And the old one?")
    });
    let_pass(&mut window, Duration::from_millis(100));
    // A click at once does nothing, on a choice or on Close.
    let _ = window.harness.runtime_mut().activate("ask-close");
    window.harness.draw();
    assert!(window.has("ask-panel"));
    // The keyboard is in the area of the panel, on no choice and no button.
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    answer_late(&mut window);
    types(&mut window, "1");
    let_pass(&mut window, Duration::from_secs(2));
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    answer_late(&mut window);
    types(&mut window, "1");
    let_pass(&mut window, Duration::from_millis(300));
    assert!(second.try_wait().unwrap().is_none(), "nothing was answered");
    assert_eq!(
        window.screen(&caller),
        screen,
        "nothing reached the terminal"
    );

    window.key(Key::Character("j".into()), command_j());
    let on = window.focused().unwrap_or_default();
    assert!(on.starts_with("ask-option"), "to the next question: {on}");
    window.key(Key::Escape, Modifiers::default());
    assert_eq!(window.focused(), terminal);
    types(&mut window, "x");
    window.until("x in the terminal", |w| w.focused().is_some());
    wait_for_screen(&mut window, &caller, "x");

    window.press("ask-option-1");
    window.press("ask-send");
    assert_eq!(
        window.answer_of(second)["answers"][0]["chosen"],
        json!(["Stay"])
    );
}

fn wait_for_screen(window: &mut Window, caller: &Caller, text: &str) {
    let deadline = Instant::now() + LIMIT;
    while !window.screen(caller).contains(text) {
        assert!(Instant::now() < deadline, "{}", window.screen(caller));
        window.harness.take_wake(Duration::from_millis(20));
        window.harness.draw();
    }
}

#[test]
fn the_keyboard_stays_at_the_notice_of_the_last_question_until_it_is_closed() {
    let mut window = Window::open();
    let caller = window.caller();
    window.harness.draw();
    let terminal = window.focused();
    let mut asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let screen = window.screen(&caller);
    window.key(Key::Character("j".into()), command_j());
    asked.kill().unwrap();
    asked.wait().unwrap();
    window.shows("ask-notice");
    window.gone("ask-panel");
    window.harness.settle(Duration::from_millis(50), LIMIT);
    assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    answer_late(&mut window);
    types(&mut window, "1");
    let_pass(&mut window, Duration::from_millis(300));
    assert_eq!(window.screen(&caller), screen);
    window.key(Key::Tab, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-notice-copy"));
    window.press("ask-notice-dismiss");
    window.gone("ask-notice");
    window.harness.settle(Duration::from_millis(50), LIMIT);
    assert_eq!(window.focused(), terminal);
}

#[test]
fn a_question_that_goes_leaves_the_keyboard_of_the_terminal_alone() {
    let mut window = Window::open();
    let caller = window.caller();
    window.harness.draw();
    let terminal = window.focused();
    let (mut first, mut second) = two_calls(&mut window, &caller);
    first.kill().unwrap();
    first.wait().unwrap();
    window.shows("ask-notice");
    window.harness.settle(Duration::from_millis(50), LIMIT);
    assert_eq!(window.focused(), terminal);
    second.kill().unwrap();
    second.wait().unwrap();
}

#[test]
fn the_notice_stays_above_the_next_question_and_its_answer() {
    const GONE: &str = "The agent no longer waits for an answer";
    let mut window = Window::open();
    let caller = window.caller();
    let (mut first, second) = two_calls(&mut window, &caller);
    first.kill().unwrap();
    first.wait().unwrap();
    window.shows("ask-notice");
    assert!(window.has("ask-panel"), "the next question is below it");
    assert!(window.texts().contains(GONE));
    let_pass(&mut window, Duration::from_millis(600));
    assert!(
        window
            .harness
            .runtime_mut()
            .activate("ask-option-0")
            .is_err(),
        "next question stays locked under safe notice until Cmd+J"
    );
    assert!(window
        .harness
        .runtime_mut()
        .shortcut(&KeyPress::new(
            Key::Character("j".into()),
            Modifiers {
                meta: true,
                ..Modifiers::default()
            }
        ))
        .expect("shortcut"));
    window.harness.settle(Duration::from_millis(50), LIMIT);
    window.harness.draw();
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(second);
    window.shows("ask-answered");
    assert!(window.has("ask-notice"), "both are said");
    assert!(window.texts().contains("Answered: Delete"));
}

#[test]
fn a_tab_that_was_closed_and_reopened_waits_for_nothing() {
    let mut window = Window::open();
    let caller = window.caller();
    let before = window.status(&caller);
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.rpc("tab.open", json!({}));
    window.rpc("tab.close", json!({"session_id": caller.session}));
    assert_eq!(window.answer_of(asked), not_answered("tab_closed"));
    window.rpc("tab.reopen", json!({}));
    window.until("the tab", |w| !w.has("ask-panel"));
    assert_eq!(window.status(&caller), before);
    assert!(!window.texts().contains("Waiting for your answer"));
}

#[test]
fn the_line_of_the_answer_goes_away() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(asked);
    // #539 Rule 5: unfold Questions to inspect the brief confirmation card.
    window.open_questions();
    window.shows("ask-answered");
    let start = Instant::now();
    window.gone("ask-answered");
    assert!(start.elapsed() > Duration::from_secs(1));
}

#[test]
fn an_own_answer_takes_no_control_characters() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    write_own(&mut window, "a\u{7}b\u{202e}c\u{1b}[2J");
    window.press("ask-send");
    assert_eq!(window.answer_of(asked)["answers"][0]["own"], "abc[2J");
}

#[test]
fn a_temporary_terminal_cannot_ask() {
    let mut window = Window::open();
    let caller = window.caller();
    let out = PathBuf::from(format!("/tmp/rt-ask-tty-{}", std::process::id()));
    let _ = std::fs::remove_file(&out);
    let script = format!(
        "printf %s '{}' | '{BIN}' ask >'{}' 2>&1; sleep 30",
        login(),
        out.display()
    );
    let mut command = Command::new(BIN);
    command.alone();
    caller.environment(&mut command);
    let mut tty = start(command.args(["tty", "--", "/bin/sh", "-c", &script]), "");
    window.until("the refusal", |_| {
        std::fs::read_to_string(&out).is_ok_and(|said| said.contains("originating"))
    });
    assert!(!window.has("ask-panel"));
    tty.kill().unwrap();
    tty.wait().unwrap();
    let _ = std::fs::remove_file(&out);
}

#[test]
fn a_caller_of_another_profile_cannot_ask() {
    let mut window = Window::open();
    let mut caller = window.caller();
    caller.profile = "nobody".into();
    let asked = caller.ask(&[], &login());
    let (code, _, err) = window.end_of(asked);
    assert_eq!(code, 1);
    assert!(err.contains("profile"), "{err}");
    window.harness.draw();
    assert!(!window.has("ask-panel"));
}

/// The first line of the window for one call of `session`, and the connection
/// that keeps the question.
fn ask_raw(window: &mut Window, caller: &Caller, session: u64) -> (UnixStream, Value) {
    let mut stream = UnixStream::connect(&window.socket).expect("the window listens");
    let request = json!({"id": 1, "method": "ask.user", "params": {
        "questions": login()["questions"],
        "_caller": {"session_id": session, "profile_id": caller.profile},
    }});
    writeln!(stream, "{request}").unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(10)))
        .unwrap();
    let deadline = Instant::now() + LIMIT;
    let mut line = Vec::new();
    while !line.ends_with(b"\n") {
        let mut byte = [0];
        if let Ok(1) = stream.read(&mut byte) {
            line.push(byte[0]);
            continue;
        }
        assert!(Instant::now() < deadline, "no first line");
        window.harness.take_wake(Duration::from_millis(5));
    }
    (stream, serde_json::from_slice(&line).expect("JSON"))
}

#[test]
fn only_so_many_questions_wait_in_the_window() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut sessions = vec![caller.session];
    for _ in 0..16 {
        window.rpc("tab.open", json!({}));
        let tabs = window.rpc("tab.list", json!({}));
        for tab in tabs["tabs"].as_array().expect("tabs") {
            if let Some(id) = tab["session_id"].as_u64() {
                if !sessions.contains(&id) {
                    sessions.push(id);
                }
            }
        }
    }
    assert_eq!(sessions.len(), 17, "each new tab has a shell");
    let mut held = Vec::new();
    for &session in &sessions[..16] {
        for _ in 0..4 {
            let (stream, first) = ask_raw(&mut window, &caller, session);
            assert_eq!(first["result"]["state"], "waiting", "{first}");
            held.push(stream);
        }
    }
    let (_, first) = ask_raw(&mut window, &caller, sessions[16]);
    let why = first["error"].as_str().unwrap_or_default();
    assert!(why.contains("64"), "{first}");
}

/// What the fonts of the app make of the panel. The harness counts 8 px for a
/// character and never wraps.
fn measured(window: &mut Window, size: (f32, f32)) -> impl Fn(&Window, &str) -> surface::Rect {
    let mut fonts = surface_wgpu::TextSystem::default();
    for font in rusterm::fonts() {
        fonts.add_font(font);
    }
    // Lay out directly at the target viewport so we do not cross the 1116 px
    // wide/narrow threshold and auto-collapse an already-open overlay (#501).
    let runtime = window.harness.runtime_mut();
    runtime.set_viewport(size.0, size.1).expect("a size");
    for _ in 0..4 {
        runtime
            .render_extended(size.0, size.1, &mut fonts)
            .expect("a frame");
    }
    |window: &Window, id: &str| {
        let runtime = window.harness.runtime();
        let node = runtime.dom().by_id(id).unwrap_or_else(|| panic!("no {id}"));
        runtime.computed().expect("a layout").nodes[node.index()].bounds
    }
}

/// Counts how often a layout asks for the size of a text. Each character is 8 px
/// wide and a text wraps at the room it has, so that the count does not depend
/// on fonts.
#[derive(Default)]
struct Counts(usize);

impl surface::TextMeasurer for Counts {
    fn measure(&mut self, text: &str, size: f32, width: Option<f32>) -> (f32, f32) {
        self.0 += 1;
        let long = 8. * text.chars().count() as f32;
        let room = width.map_or(long, |width| width.max(8.));
        let lines = (long / room).ceil().max(1.);
        (long.min(room), lines * size * 1.5)
    }
}

/// The measures of one full layout of the window, of which nothing is kept. A
/// pick and a key in the own answer can cost that much.
fn measures_of_a_layout(window: &Window) -> usize {
    let mut counts = Counts::default();
    let dom = window.harness.runtime().dom();
    surface::LayoutEngine::default()
        .compute(dom, 1200., 800., &mut counts)
        .expect("a layout");
    counts.0
}

#[test]
fn the_measures_of_a_layout_grow_in_a_straight_line_with_the_texts() {
    let mut window = Window::open();
    let caller = window.caller();
    let without = measures_of_a_layout(&window);
    let mut opened = false;
    let mut with = |options: usize| {
        let labels: Vec<_> = (1..=options).map(|n| format!("Way {n}")).collect();
        let labels: Vec<_> = labels.iter().map(String::as_str).collect();
        let asked = caller.ask(&[], &call(&[question("Way", "Which way?", &labels)]));
        // After ask-close on a pure Shell tab, inspector-questions temporarily
        // unmounts while inspector_page stays Questions, so waiting-dot stays hidden.
        if !opened {
            window.shows("inspector-waiting-dot");
            window.open_questions();
            opened = true;
        }
        window.until("question options", |w| {
            w.has("ask-panel")
                && w.texts().contains("Which way?")
                && w.has(&format!("ask-option-{}", options - 1))
        });
        let count = measures_of_a_layout(&window);
        window.press("ask-close");
        window.press("ask-stop-confirm");
        window.answer_of(asked);
        window.gone("ask-panel");
        count
    };
    let (two, three, four) = (with(2), with(3), with(4));
    eprintln!("measures: {without} without the panel; {two}, {three}, {four} with it");
    // Each choice brings two texts, and the panel has about ten more. A few
    // passes for each.
    let panel = four.saturating_sub(without);
    assert!(panel <= 200, "{panel}");
    assert!(four - three <= three - two + 4, "{two} {three} {four}");
    assert!(four - two <= 40, "{two} {four}");
}

#[test]
fn long_texts_wrap_and_every_control_stays_in_the_window() {
    let text = "Which of these ways should the sign-in of the new web page take, given \
                that the old one is still used by some people who have not moved yet, and \
                that the page has to be ready before the end of the month?"
        .to_owned();
    let about = "It keeps the accounts that exist and needs a second screen for people who \
                 sign in for the first time, which takes a few days more to build and test.";
    let one = |n: usize| {
        let options: Vec<_> = (1..=4)
            .map(|o| {
                json!({"label": format!("Way number {o} with the longer name of it"),
                       "description": about})
            })
            .collect();
        json!({"name": format!("Sign-in part {n}"), "question": text, "options": options})
    };
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &call(&[one(1), one(2), one(3), one(4)]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    for size in [(900., 600.), (1200., 800.)] {
        window.harness.resize(size.0, size.1);
        window.open_questions();
        let bounds = measured(&mut window, size);
        let panel = bounds(&window, "ask-panel");
        assert!(
            panel.width <= 320.
                && panel.x >= 0.
                && panel.x + panel.width <= size.0
                && panel.y >= 0.
                && panel.y + panel.height <= size.1,
            "{size:?}: {panel:?}"
        );
        assert!(
            !window.has("ask-send"),
            "{size:?}: multi-question single choice has no Next button before own text"
        );
        for id in ["ask-fold", "ask-close", "ask-own"] {
            let at = bounds(&window, id);
            assert!(
                at.x >= panel.x
                    && at.x + at.width <= panel.x + panel.width
                    && at.y >= panel.y
                    && at.y + at.height <= panel.y + panel.height
                    && at.y + at.height <= size.1,
                "{size:?} {id}: {at:?} in {panel:?}"
            );
        }
        for n in 0..4 {
            let at = bounds(&window, &format!("ask-option-{n}"));
            assert!(
                at.x >= panel.x && at.x + at.width <= panel.x + panel.width,
                "{size:?}: choice {n} {at:?} in {panel:?}"
            );
            assert!(at.height > 60., "the explanation wraps: {at:?}");
        }
        let asks = bounds(&window, "ask-question");
        assert!(asks.height > 30., "the question wraps: {asks:?}");
        assert!(asks.x + asks.width <= panel.x + panel.width, "{asks:?}");
    }
    assert!(window.texts().contains("Enter"), "the key is named");

    window.harness.resize(900., 600.);
    window.open_questions();
    for _ in 0..4 {
        window.press("ask-option-0");
    }
    window.shows("ask-row-3");
    let bounds = measured(&mut window, (900., 600.));
    let panel = bounds(&window, "ask-panel");
    assert!(
        panel.width <= 320. && panel.y + panel.height <= 600.,
        "{panel:?}"
    );
    for id in ["ask-close", "ask-send", "ask-back"] {
        let at = bounds(&window, id);
        assert!(at.y + at.height <= panel.y + panel.height, "{id}: {at:?}");
    }
    let row = bounds(&window, "ask-row-0");
    assert!(row.x + row.width <= panel.x + panel.width, "{row:?}");
    // Two lines of the question and one of the answer, one below the other.
    assert!(row.height > 55., "{row:?}");
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // Long-text multi-choice question where Next (ask-send) is shown: verify
    // the full 4-direction bounds check for every control including ask-send.
    // inspector_page is already Questions (though temporarily unmounted on Shell
    // after ask-close), so wait directly for ask-panel and ask-send.
    let mut multi = one(1);
    multi["multiple"] = json!(true);
    let asked_multi = caller.ask(&[], &call(&[multi, one(2)]));
    window.open_questions();
    window.shows("ask-send");
    for size in [(900., 600.), (1200., 800.)] {
        window.harness.resize(size.0, size.1);
        window.open_questions();
        let bounds = measured(&mut window, size);
        let panel = bounds(&window, "ask-panel");
        assert!(
            panel.width <= 320.
                && panel.x >= 0.
                && panel.x + panel.width <= size.0
                && panel.y >= 0.
                && panel.y + panel.height <= size.1,
            "{size:?}: {panel:?}"
        );
        for id in ["ask-fold", "ask-close", "ask-own", "ask-send"] {
            let at = bounds(&window, id);
            assert!(
                at.x >= panel.x
                    && at.x + at.width <= panel.x + panel.width
                    && at.y >= panel.y
                    && at.y + at.height <= panel.y + panel.height
                    && at.y + at.height <= size.1,
                "{size:?} {id}: {at:?} in {panel:?}"
            );
        }
        for n in 0..4 {
            let at = bounds(&window, &format!("ask-option-{n}"));
            assert!(at.height > 60., "{size:?}: choice {n} wraps: {at:?}");
        }
    }
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked_multi);
    window.gone("ask-panel");
}

/// The id of what scrolls in the panel.
fn scroller(window: &Window) -> String {
    let dom = window.harness.runtime().snapshot().dom;
    let node = dom
        .nodes
        .iter()
        .find(|node| node.name() == "The question and its answers")
        .expect("what scrolls");
    node.stable_id().expect("an id").to_owned()
}

/// Whether the node `id` is wholly in the part of the panel that is seen.
fn in_view(window: &Window, id: &str) -> bool {
    let runtime = window.harness.runtime();
    let bounds = |id: &str| {
        let node = runtime.dom().by_id(id).unwrap_or_else(|| panic!("no {id}"));
        runtime.computed().expect("a layout").nodes[node.index()].bounds
    };
    // What is laid out has the scrolling in it already.
    let (seen, at) = (bounds(&scroller(window)), bounds(id));
    at.y >= seen.y - 1. && at.y + at.height <= seen.y + seen.height + 1.
}

#[test]
fn the_choice_with_the_keyboard_is_scrolled_into_view() {
    let mut window = Window::open();
    let caller = window.caller();
    window.harness.resize(900., 600.);
    let asked = caller.ask(
        &[],
        &call(&[question(
            "Way",
            "Which way?",
            &["One", "Two", "Three", "Four"],
        )]),
    );
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), command_j());
    window.shows("ask-panel");
    assert!(!in_view(&window, "ask-option-3"), "the window is small");
    window.key(Key::Character("4".into()), Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-3"));
    assert!(in_view(&window, "ask-option-3"));
    window.key(Key::Character("1".into()), Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-0"));
    assert!(in_view(&window, "ask-option-0"));
    window.key(Key::ArrowDown, Modifiers::default());
    window.key(Key::ArrowDown, Modifiers::default());
    window.key(Key::ArrowDown, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-3"));
    assert!(in_view(&window, "ask-option-3"));
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

#[test]
fn a_small_window_gives_the_panel_more_and_keeps_six_rows_of_the_terminal() {
    let mut window = Window::open();
    let caller = window.caller();
    window.harness.resize(900., 600.);
    let grid = format!("terminal-grid-{}", caller.session);
    // The default size of the font has lines of this height.
    let rows = 6. * 17.;
    let height = |window: &mut Window, id: &str| {
        let bounds = measured(window, (900., 600.));
        bounds(window, id).height
    };
    let grid_before = height(&mut window, &grid);
    assert!(grid_before >= rows);

    let text = "Which of these ways? ".repeat(14);
    let (mut first, second) = (
        caller.ask(&[], &call(&[question("A", &text, &["Keep", "Move"])])),
        caller.ask(&[], &call(&[question("B", &text, &["Delete", "Stay"])])),
    );
    window.shows("inspector-waiting-dot");
    assert!(
        !window.has("ask-panel"),
        "narrow overlay stays closed until opened"
    );
    window.open_questions();
    window.shows("ask-panel");

    // In narrow overlay mode, the Inspector floats over the right edge without
    // compressing the terminal height or width (#501).
    let bounds = measured(&mut window, (900., 600.));
    let panel = bounds(&window, "ask-panel");
    assert!(
        panel.width <= 320.5 && panel.y + panel.height <= 600.5,
        "{panel:?}"
    );
    let grid_with_panel = bounds(&window, &grid).height;
    assert!(
        (grid_with_panel - grid_before).abs() <= 0.5 && grid_with_panel >= rows,
        "narrow overlay must not shrink terminal: before={grid_before}, with_panel={grid_with_panel}"
    );

    // With a notice above the panel the terminal rows stay unchanged too.
    let_pass(&mut window, Duration::from_millis(600));
    first.kill().unwrap();
    first.wait().unwrap();
    window.shows("ask-notice");
    assert!(
        (height(&mut window, &grid) - grid_before).abs() <= 0.5,
        "notice inside overlay must not shrink terminal"
    );
    assert!(window
        .harness
        .runtime_mut()
        .shortcut(&KeyPress::new(
            Key::Character("j".into()),
            Modifiers {
                meta: true,
                ..Modifiers::default()
            }
        ))
        .expect("shortcut"));
    window.harness.settle(Duration::from_millis(50), LIMIT);
    window.harness.draw();
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(second);
    window.gone("ask-panel");
}

#[test]
fn resize_keeps_panel_inside_window_on_first_frame() {
    let mut fonts = surface_wgpu::TextSystem::default();
    for font in rusterm::fonts() {
        fonts.add_font(font);
    }
    let mut window = Window::open();
    let caller = window.caller();
    let text = "Which of these ways? ".repeat(14);
    let mut asked = caller.ask(&[], &call(&[question("A", &text, &["Keep", "Move"])]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    // Settle layout at 1200x800 first so measured heights come from the taller window.
    let runtime = window.harness.runtime_mut();
    runtime.set_viewport(1200., 800.).expect("wide viewport");
    for _ in 0..4 {
        runtime
            .render_extended(1200., 800., &mut fonts)
            .expect("wide frame");
    }

    // Now force the slow order: shrink to 900x600 and inspect the VERY FIRST frame
    // rendered at the new viewport, before any follow-up `node_geometry_changed` frame.
    runtime.set_viewport(900., 600.).expect("short viewport");
    // Re-open the overlay if crossing the wide/narrow threshold collapsed it.
    if runtime.dom().by_id("ask-panel").is_none() {
        runtime
            .activate("inspector-toggle-btn")
            .expect("open overlay");
    }
    runtime
        .render_extended(900., 600., &mut fonts)
        .expect("single resized frame");

    let dom = runtime.dom();
    let layout = runtime.computed().expect("layout");
    let bounds = |id: &str| {
        let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
        layout.nodes[node.index()].bounds
    };
    let panel = bounds("ask-panel");
    assert!(
        panel.y >= 0. && panel.y + panel.height <= 600.5,
        "first frame after resize must keep ask-panel inside 600 px: {panel:?}"
    );
    for id in ["ask-fold", "ask-close", "ask-own"] {
        let at = bounds(id);
        assert!(
            at.y >= panel.y && at.y + at.height <= 600.5,
            "first frame after resize must keep {id} inside 600 px: {at:?} (panel={panel:?})"
        );
    }

    // Also verify staying in narrow mode and shrinking 900x760 -> 900x600 in ONE frame
    // (no threshold crossing, overlay stays open continuously).
    runtime.set_viewport(900., 760.).expect("tall narrow");
    for _ in 0..4 {
        runtime
            .render_extended(900., 760., &mut fonts)
            .expect("tall narrow frame");
    }
    runtime.set_viewport(900., 600.).expect("short narrow");
    runtime
        .render_extended(900., 600., &mut fonts)
        .expect("single narrow shrink frame");
    let dom = runtime.dom();
    let layout = runtime.computed().expect("layout");
    let panel = layout.nodes[dom.by_id("ask-panel").expect("ask-panel").index()].bounds;
    assert!(
        panel.y >= 0. && panel.y + panel.height <= 600.5,
        "single frame narrow shrink must keep ask-panel inside 600 px: {panel:?}"
    );

    let _ = asked.kill();
    let _ = asked.wait();
}

#[derive(Default)]
struct Spy(Mutex<Vec<Notification>>);

impl Notifier for Spy {
    fn send(&self, notification: &Notification) {
        self.0.lock().expect("the list").push(notification.clone());
    }
}

#[test]
fn a_question_in_a_hidden_tab_sends_a_notification() {
    let spy = Arc::new(Spy::default());
    let mut window = Window::telling(Arc::clone(&spy) as Arc<dyn Notifier>);
    let hidden = window.hidden_caller();
    let_pass(&mut window, Duration::from_millis(600));
    assert!(spy.0.lock().expect("the list").is_empty());

    let asked = hidden.ask(&[], &login());
    window.until("no notification", |_| {
        !spy.0.lock().expect("the list").is_empty()
    });
    {
        let told = spy.0.lock().expect("the list");
        assert!(
            told[0].title.ends_with("needs an answer"),
            "{}",
            told[0].title
        );
        assert_eq!(told[0].body, "A question is waiting in the window");
    }
    let mut asked = asked;
    asked.kill().expect("the caller ends");
    asked.wait().expect("the caller ends");
}

#[test]
fn the_tab_that_asks_comes_first_in_a_sort_by_status() {
    let mut window = Window::open();
    let shown = window.caller();
    let hidden = window.hidden_caller();
    window.press("tab-count");
    window.press("tab-sort-status");
    assert_eq!(window.order(), [shown.session, hidden.session]);

    let mut asked = hidden.ask(&[], &login());
    let deadline = Instant::now() + LIMIT;
    while window.order() != [hidden.session, shown.session] {
        assert!(Instant::now() < deadline, "the tab that asks stays behind");
        window.harness.take_wake(Duration::from_millis(20));
    }
    asked.kill().expect("the caller ends");
    asked.wait().expect("the caller ends");
}

#[test]
fn a_long_answer_is_one_line_and_the_line_of_answers_stays_small() {
    let mut window = Window::open();
    let caller = window.caller();
    let one = |n: usize| question(&format!("Part {n}"), "Why?", &["One", "Two"]);
    let asked = caller.ask(&[], &call(&[one(1), one(2), one(3), one(4)]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let long = "because of many things that take long to say ".repeat(40);
    for _ in 0..4 {
        window.press("ask-own");
        types(&mut window, &long);
        window.press("ask-send");
    }
    window.press("ask-send");
    // #539 Rule 5: unfold Questions to inspect the brief confirmation card.
    window.open_questions();
    window.shows("ask-answered");
    window.harness.resize(900., 600.);
    window.open_questions();
    // Fold Overview so the non-waiting confirmation card fits inside the 600px viewport.
    if window.has("info-auto-nudge") {
        window.press("inspector-section-overview");
    }
    let bounds = measured(&mut window, (900., 600.));
    let line = bounds(&window, "ask-answered");
    // Four lines of 20 px and the frame.
    assert!(line.height <= 112., "{line:?}");
    assert!(line.y + line.height <= 600., "{line:?}");
    window.answer_of(asked);
}

#[test]
fn a_long_name_of_a_question_is_one_line() {
    let mut window = Window::open();
    let caller = window.caller();
    let one = |n: usize| question(&format!("Sign-in of the web {n}"), "Why?", &["One", "Two"]);
    let asked = caller.ask(&[], &call(&[one(1), one(2), one(3), one(4)]));
    window.harness.resize(900., 600.);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let size = measured(&mut window, (900., 600.));
    for n in 0..4 {
        let tab = size(&window, &format!("ask-tab-{n}"));
        let name = size(&window, &format!("ask-tab-{n}-name")).height;
        assert!(tab.height <= 32.5, "{tab:?}");
        assert!(name <= 20., "the name of question {n} takes {name} px");
    }
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

#[test]
fn a_second_notice_keeps_the_text_of_the_first() {
    let mut window = Window::open();
    let caller = window.caller();
    for text in ["Keep the first?", "Keep the second?"] {
        let mut asked = caller.ask(&[], &call(&[question("A", text, &["Yes", "No"])]));
        if !window.has("inspector-questions") {
            window.shows("inspector-waiting-dot");
            window.open_questions();
        }
        window.until(text, |w| w.has("ask-panel") && w.texts().contains(text));
        asked.kill().expect("the caller ends");
        asked.wait().expect("the caller ends");
        window.until("the question", |w| !w.has("ask-panel"));
    }
    window.press("ask-notice-copy");
    let copied = window
        .clipboard
        .get_text()
        .expect("a clipboard")
        .expect("a text");
    assert!(copied.contains("Keep the first?"), "{copied}");
    assert!(copied.contains("Keep the second?"), "{copied}");
}

#[test]
fn the_notification_of_a_profile_behind_says_that_its_tab_waits() {
    let spy = Arc::new(Spy::default());
    let mut window = Window::telling(Arc::clone(&spy) as Arc<dyn Notifier>);
    let behind = window.caller();
    window.press("profile-menu-button");
    window.press("profile-add");
    types(&mut window, "Work");
    window.press("profile-confirm");
    window.press("profile-close");
    window.shows("empty-connect");

    let mut asked = behind.ask(&[], &login());
    window.until("no notification", |_| {
        !spy.0.lock().expect("the list").is_empty()
    });
    let said = spy.0.lock().expect("the list")[0].body.clone();
    assert_eq!(
        said,
        format!("Session · {}", rusterm::Status::Waiting.label())
    );
    asked.kill().expect("the caller ends");
    asked.wait().expect("the caller ends");
}

/// The thumb of the scroll bar is 10 px wide and lies at the right edge of what
/// scrolls (review of #474).
#[test]
fn the_scroll_bar_lies_over_no_text_of_a_question() {
    let mut window = Window::open();
    let caller = window.caller();
    let text = "Which of these ways should the sign-in take? ".repeat(6);
    let about = "It keeps the accounts that exist and needs a second screen. ".repeat(3);
    let options: Vec<_> = (1..=4)
        .map(|n| json!({"label": format!("Way {n}"), "description": about}))
        .collect();
    let one = json!({"name": "Way", "question": text, "options": options});
    let asked = caller.ask(&[], &call(&[one]));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let bounds = measured(&mut window, (1200., 800.));
    let area = bounds(&window, &scroller(&window));
    for id in ["ask-question", "ask-option-3"] {
        let at = bounds(&window, id);
        assert!(
            at.x + at.width <= area.x + area.width - 10.,
            "{id}: {at:?} in {area:?}"
        );
    }
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

#[test]
fn the_header_of_long_names_stays_one_line() {
    let mut window = Window::open();
    let caller = window.caller();
    // 12 characters and 20, the most.
    let mut opened = false;
    for name in ["Sign-in web ", "WWWWWWW of the web "] {
        let one = |n: usize| question(&format!("{name}{n}"), "Why?", &["One", "Two"]);
        let asked = caller.ask(&[], &call(&[one(1), one(2), one(3), one(4)]));
        // After ask-close on a pure Shell tab, inspector_page stays Questions
        // while inspector-questions temporarily unmounts, so waiting-dot stays hidden.
        if !opened {
            window.shows("inspector-waiting-dot");
            window.open_questions();
            opened = true;
        }
        window.until("header question", |w| {
            w.has("ask-panel") && w.has("ask-tab-3")
        });
        for size in [(1200., 800.), (1000., 700.), (900., 600.)] {
            window.harness.resize(size.0, size.1);
            window.open_questions();
            let bounds = measured(&mut window, size);
            let panel = bounds(&window, "ask-panel");
            for id in ["ask-title", "ask-by"] {
                let at = bounds(&window, id);
                assert!(
                    at.x + at.width <= panel.x + panel.width,
                    "{size:?} {id} overflows panel: {at:?} in {panel:?}"
                );
                assert!(at.height <= 20., "{size:?} {id} wraps: {at:?}");
            }
            // The names are cut, not pushed out of the line.
            let fold = bounds(&window, "ask-fold");
            for n in 0..4 {
                let at = bounds(&window, &format!("ask-tab-{n}"));
                let name = bounds(&window, &format!("ask-tab-{n}-name"));
                assert!(name.height <= 20., "{size:?} name {n}: {name:?}");
                if at.y < fold.y + fold.height {
                    assert!(at.x + at.width <= fold.x, "{size:?} name {n}: {at:?}");
                }
                assert!(
                    name.x + name.width <= at.x + at.width,
                    "{size:?} name {n} is cut by its tab: {name:?} in {at:?}"
                );
                let number = bounds(&window, &format!("ask-tab-{n}-number"));
                assert!(
                    number.width >= 6. && number.height <= 20.,
                    "{size:?} number {n}: {number:?}"
                );
            }
        }
        window.press("ask-close");
        window.press("ask-stop-confirm");
        window.answer_of(asked);
        window.gone("ask-panel");
        window.harness.resize(1200., 800.);
    }
}

/// What Claude Code gives its `PreToolUse` hook (#469).
fn hook_input(tool: &str, input: Value) -> Value {
    json!({
        "session_id": "made-up",
        "cwd": "/tmp",
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": input,
    })
}

fn claude_question(text: &str, header: &str, several: bool, labels: &[&str]) -> Value {
    let options: Vec<_> = labels
        .iter()
        .map(|label| json!({"label": label, "description": "What it means."}))
        .collect();
    json!({"question": text, "header": header, "multiSelect": several, "options": options})
}

fn tea() -> Value {
    json!({"questions": [claude_question("Tea or coffee?", "Drink", false, &["Tea", "Coffee"])]})
}

impl Caller {
    /// `rusterm ask-hook claude` with `input` on stdin.
    fn hook(&self, args: &[&str], input: &str) -> Child {
        let mut command = Command::new(BIN);
        command.alone();
        self.environment(&mut command);
        start(command.args(["ask-hook", "claude"]).args(args), input)
    }
}

/// A hook that leaves the question to Claude Code: it prints nothing and ends
/// with 0.
fn says_nothing(window: &mut Window, hook: Child, what: &str) {
    let (code, out, _) = window.end_of(hook);
    assert_eq!((code, out.trim()), (0, ""), "{what}");
}

#[test]
fn a_question_of_claude_code_is_answered_in_the_window() {
    let mut window = Window::open();
    let caller = window.caller();
    let first = "Which \"way\"\nshould 登入 take?";
    let input = json!({
        "questions": [
            claude_question(first, "Way", false, &["Keep, as \"is\"", "Move"]),
            claude_question("Which extras?", "Extras", true, &["Milk, warm", "糖", "Lemon"]),
        ],
        "metadata": {"source": "made-up"},
    });
    let hook = caller.hook(
        &[],
        &hook_input("AskUserQuestion", input.clone()).to_string(),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    // Single-choice Q1 advances directly to Q2 on click.
    window.press("ask-option-0");
    window.press("ask-option-0");
    window.press("ask-option-1");
    window.press("ask-send");
    window.press("ask-send");

    let said = window.answer_of(hook);
    let mut updated = input;
    updated["answers"] = json!({
        first: "Keep, as \"is\"",
        "Which extras?": "Milk, warm,糖",
    });
    assert_eq!(
        said,
        json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": updated,
        }})
    );
}

#[test]
fn an_own_answer_goes_back_as_it_was_written() {
    let mut window = Window::open();
    let caller = window.caller();
    let hook = caller.hook(&[], &hook_input("AskUserQuestion", tea()).to_string());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.press("ask-own");
    let own = "neither, \"mate\" — 烏龍茶";
    types(&mut window, own);
    window.press("ask-send");
    let said = window.answer_of(hook);
    let answers = &said["hookSpecificOutput"]["updatedInput"]["answers"];
    assert_eq!(answers, &json!({"Tea or coffee?": own}));
}

/// The hook allows the question tool only, whatever the matcher let through.
#[test]
fn the_hook_says_nothing_for_another_tool_or_an_input_it_does_not_know() {
    let mut window = Window::open();
    let caller = window.caller();
    let with = |key: &str, value: Value| {
        let mut input = tea();
        input[key] = value;
        hook_input("AskUserQuestion", input).to_string()
    };
    let in_option = |key: &str| {
        let mut input = tea();
        input["questions"][0]["options"][0][key] = json!("x");
        hook_input("AskUserQuestion", input).to_string()
    };
    let one = claude_question("Why?", "Why", false, &["A", "B"]);
    let long = "x".repeat(61);
    let cases = [
        ("another tool", hook_input("Bash", tea()).to_string()),
        ("no tool name", json!({"tool_input": tea()}).to_string()),
        ("no JSON", "{\"tool_name\": \"AskUserQuestion\",".to_owned()),
        ("a preview", in_option("preview")),
        ("a new field of an option", in_option("icon")),
        ("a new field", with("layout", json!("wide"))),
        (
            "answers that are there",
            with("answers", json!({"Tea or coffee?": "Tea"})),
        ),
        (
            "five questions",
            with("questions", json!([one, one, one, one, one])),
        ),
        (
            "twice the same question",
            with("questions", json!([one, one])),
        ),
        (
            "a label that is too long",
            with(
                "questions",
                json!([claude_question("Why?", "Why", false, &[&long, "B"])]),
            ),
        ),
    ];
    for (what, input) in cases {
        let hook = caller.hook(&[], &input);
        says_nothing(&mut window, hook, what);
        assert!(!window.has("ask-panel"), "{what}");
    }
}

#[test]
fn a_question_that_the_user_closes_goes_back_to_claude_code() {
    let mut window = Window::open();
    let caller = window.caller();
    let hook = caller.hook(&[], &hook_input("AskUserQuestion", tea()).to_string());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.press("ask-close");
    window.press("ask-stop-confirm");
    // #537: closing sends `stopped`, so the hook denies with the full JSON in permissionDecisionReason.
    let (code, out, _) = window.end_of(hook);
    assert_eq!(code, 0);
    let hook_out: Value = serde_json::from_str(&out).expect("hook json");
    assert_eq!(hook_out["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason: Value = serde_json::from_str(
        hook_out["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        reason,
        json!({"result": "not_answered", "reason": "stopped", "next": STOPPED_NEXT})
    );
}

#[test]
fn a_question_near_the_limit_of_the_hook_goes_back_and_the_panel_says_so() {
    let mut window = Window::open();
    let caller = window.caller();
    let hook = caller.hook(
        &["--timeout", "2"],
        &hook_input("AskUserQuestion", tea()).to_string(),
    );
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    says_nothing(&mut window, hook, "late");
    window.shows("ask-notice");
    let said = window.texts();
    assert!(
        said.contains("The question went back to the agent"),
        "{said}"
    );
}

#[test]
fn without_a_window_that_takes_it_the_hook_says_nothing() {
    let input = hook_input("AskUserQuestion", tea()).to_string();
    let older = other_window(r#"{"id":1,"ok":false,"error":"unknown method ask.user"}"#);
    for socket in [socket_path("closed"), older] {
        let caller = Caller {
            socket,
            session: 1,
            profile: "default".to_owned(),
        };
        let out = caller
            .hook(&[], &input)
            .wait_with_output()
            .expect("the hook");
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    }
}

/// The script of the plugin runs the program only in a tab with the integration
/// on, and never fails a tool of Claude Code.
#[test]
fn the_script_of_the_hook_runs_only_in_a_tab_and_never_fails() {
    use std::os::unix::fs::PermissionsExt;
    let folder = PathBuf::from(format!("/tmp/rt-ask-script-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let stand_in = folder.join("stand in's");
    let program = |end: &str| {
        let text = format!("#!/bin/sh\ncat >/dev/null\necho \"said $*\"\nexit {end}\n");
        std::fs::write(&stand_in, text).unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/hooks/ask");
    let run = |change: Option<(&str, &str)>| {
        let mut command = Command::new("/bin/sh");
        command.alone();
        command
            .arg(&script)
            .env("RUSTERM_SESSION_ID", "7")
            .env("RUSTERM_SOCKET", "/tmp/made-up.sock")
            .env("RUSTERM_ASK_HOOK", &stand_in);
        if let Some((name, value)) = change {
            command.env(name, value);
        }
        let out = start(&mut command, "{}").wait_with_output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        )
    };
    program("0");
    assert_eq!(run(None), (Some(0), "said ask-hook claude".to_owned()));
    for change in [
        ("RUSTERM_AGENT_CONTEXT", "0"),
        ("RUSTERM_SESSION_ID", ""),
        ("RUSTERM_SOCKET", ""),
        ("RUSTERM_ASK_HOOK", ""),
        ("RUSTERM_ASK_HOOK", "/tmp/not/there"),
    ] {
        assert_eq!(run(Some(change)), (Some(0), String::new()), "{change:?}");
    }
    // 2 would keep the tool from running.
    program("2");
    assert_eq!(run(None), (Some(0), String::new()));
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn the_plugin_hooks_the_question_tool_alone() {
    let hooks: Value = serde_json::from_str(include_str!("../plugin/hooks/hooks.json")).unwrap();
    let before = hooks["hooks"]["PreToolUse"].as_array().expect("the hook");
    assert_eq!(before.len(), 1);
    assert_eq!(before[0]["matcher"], "AskUserQuestion");
    let hook = &before[0]["hooks"][0];
    assert_eq!(hook["command"], "sh \"${CLAUDE_PLUGIN_ROOT}\"/hooks/ask");
    // The program ends 10 s before this.
    assert_eq!(hook["timeout"], 600);
}

/// What `rustermd` hears of the panels, one list after the other.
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
    while last.as_deref() != Some(wanted) {
        window.harness.draw();
        window.harness.take_wake(Duration::from_millis(10));
        last = asking.try_iter().last().or(last);
        assert!(Instant::now() < deadline, "{wanted:?}, heard {last:?}");
    }
}

/// `rustermd` is told which tabs have a panel: a question, or the notice of a
/// question whose caller left. It types nothing into those (#468).
#[test]
fn rustermd_hears_which_tabs_have_a_panel() {
    let (daemon, socket, asking) = daemon_that_hears("panels");
    let mut window = Window::on(Arc::new(rusterm::notify::NoopNotifier), socket);
    let caller = window.caller();
    hears(&mut window, &asking, &[]);
    // Answering clears `asking`.
    let asked = caller.ask(&[], &login());
    hears(&mut window, &asking, &[caller.session]);
    window.open_questions();
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(asked);
    hears(&mut window, &asking, &[]);

    // #537 Rule 11: after `stopped`, the tab stays in `asking` so Auto-Ask leaves it alone.
    let asked = caller.ask(&[], &login());
    hears(&mut window, &asking, &[caller.session]);
    window.open_questions();
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
    let_pass(&mut window, Duration::from_millis(200));
    assert!(asking.try_iter().all(|heard| heard == [caller.session]));

    // Clear `stopped` by sending a message to the tab (next input or message resumes Auto-Ask).
    window.rpc(
        "tab.send",
        json!({"session_id": caller.session, "text": "ok", "enter": true}),
    );
    hears(&mut window, &asking, &[]);

    let mut asked = caller.ask(&[], &login());
    hears(&mut window, &asking, &[caller.session]);
    asked.kill().expect("the caller ends");
    asked.wait().expect("the caller ends");
    // The notice that stays is a panel too.
    window.shows("ask-notice");
    let_pass(&mut window, Duration::from_secs(1));
    assert!(asking.try_iter().all(|heard| heard == [caller.session]));
    daemon.shutdown();
}

/// The agent can end its turn while its question waits. The tab stays
/// "waiting", and the user is told once.
#[test]
fn a_turn_that_ends_while_a_question_waits_tells_nothing_new() {
    let spy = Arc::new(Spy::default());
    let mut window = Window::telling(Arc::clone(&spy) as Arc<dyn Notifier>);
    let hidden = window.hidden_caller();
    let_pass(&mut window, Duration::from_millis(600));
    let mut asked = hidden.ask(&[], &login());
    window.until("no notification", |_| {
        !spy.0.lock().expect("the list").is_empty()
    });
    let report = |state: &str| format!("printf '\\033]7501;state={state}:app=claude-code\\007'");
    let script = format!(
        "{}; sleep 0.3; {}; echo ended",
        report("working"),
        report("done")
    );
    window.rpc(
        "tab.send",
        json!({"session_id": hidden.session, "text": script}),
    );
    let deadline = Instant::now() + LIMIT;
    while !window.screen(&hidden).lines().any(|line| line == "ended") {
        assert!(Instant::now() < deadline, "{}", window.screen(&hidden));
        window.harness.take_wake(Duration::from_millis(20));
    }
    let_pass(&mut window, Duration::from_secs(1));
    assert_eq!(window.status(&hidden), "waiting");
    let told = spy.0.lock().expect("the list").len();
    assert_eq!(told, 1, "one notification");
    asked.kill().expect("the caller ends");
    asked.wait().expect("the caller ends");
}

/// The notice of the judge and the panel stand one below the other, and no
/// button of either is hidden. With `RUSTERM_TEST_PICTURES`, a picture of each
/// size is written there.
#[test]
fn the_notice_of_the_judge_and_the_panel_both_show_their_buttons() {
    let (daemon, socket, asking) = daemon_that_hears("both");
    let mut window = Window::on(Arc::new(rusterm::notify::NoopNotifier), socket);
    let caller = window.caller();
    hears(&mut window, &asking, &[]);
    let notice = rusterm::judge::Notice::Decided {
        question: "README 裡還有幾個錯字，另外測試的說明和現在的指令對不上，要我順便一起改掉並更新範例嗎？".into(),
    };
    daemon
        .state()
        .notify_auto_nudge_fired(caller.session, notice.reason(), 1500);
    window.shows("auto-nudge-show");
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    for (width, height) in [(1200., 800.), (900., 600.)] {
        window.harness.resize(width, height);
        window.open_questions();
        window.harness.settle(Duration::from_millis(100), LIMIT);
        window.harness.draw();
        let bounds = |id: &str| {
            let shown = window.harness.runtime();
            let node = shown.dom().by_id(id).unwrap_or_else(|| panic!("no {id}"));
            shown.computed().expect("a layout").nodes[node.index()].bounds
        };
        let panel = bounds("ask-panel");
        let show = bounds("auto-nudge-show");
        for (id, of) in [
            ("auto-nudge-show", show),
            ("ask-close", bounds("ask-close")),
            ("ask-send", bounds("ask-send")),
        ] {
            let inside = of.x >= 0. && of.y >= 0.;
            let inside = inside && of.x + of.width <= width && of.y + of.height <= height;
            assert!(
                inside && of.height >= 24.,
                "{id} at {width}x{height}: {of:?}"
            );
        }
        let apart = show.y + show.height <= panel.y
            || panel.y + panel.height <= show.y
            || show.x + show.width <= panel.x
            || panel.x + panel.width <= show.x;
        if width >= 1116. {
            assert!(apart, "at {width}x{height}: {show:?} and {panel:?}");
        } else {
            // In narrow overlay mode, confirm ask buttons are reachable while
            // open, then close the overlay back to the terminal and verify the
            // judge button is unobstructed and clickable with the pending ask
            // and terminal focus preserved.
            let term_id = format!("terminal-input-{}", caller.session);
            window.press("inspector-return-btn");
            window.gone("inspector-pane");
            window.shows("inspector-waiting-dot");
            assert_eq!(window.focused().as_deref(), Some(term_id.as_str()));
            let shown_after = window.harness.runtime();
            let show_node = shown_after
                .dom()
                .by_id("auto-nudge-show")
                .expect("auto-nudge-show visible after closing overlay");
            let show_after =
                shown_after.computed().expect("a layout").nodes[show_node.index()].bounds;
            assert!(
                show_after.x >= 0.
                    && show_after.y >= 0.
                    && show_after.x + show_after.width <= width
                    && show_after.y + show_after.height <= height
                    && show_after.height >= 24.,
                "auto-nudge-show after closing overlay: {show_after:?}"
            );
            assert!(
                !window.has("inspector-pane"),
                "overlay stays closed when inspecting judge button"
            );
            // Click `auto-nudge-show` and verify it opens the terminal search bar
            // with the expected query prefix, then close search and verify focus
            // returns to the terminal and the pending question stays intact.
            window.press("auto-nudge-show");
            window.shows("terminal-search-bar");
            window.press("terminal-search-close");
            window.gone("terminal-search-bar");
            assert_eq!(window.focused().as_deref(), Some(term_id.as_str()));
            // Re-open Questions and verify the waiting question is still intact.
            window.open_questions();
            window.shows("ask-panel");
            assert!(window.has("ask-close") && window.has("ask-send"));
        }
        if let Some(folder) = std::env::var_os("RUSTERM_TEST_PICTURES") {
            let file = PathBuf::from(folder).join(format!("judge-and-panel-{width}.bmp"));
            picture(&mut window, (width, height), &file);
        }
    }
    drop(asked);
    daemon.shutdown();
}

/// Draws the window on the GPU, with no window on the desktop, into a bitmap.
fn picture(window: &mut Window, (width, height): (f32, f32), file: &std::path::Path) {
    let mut renderer = gpu_renderer();
    let list = window
        .harness
        .runtime_mut()
        .render_extended(width, height, &mut renderer.text)
        .expect("a frame");
    let size = (width as u32 * 2, height as u32 * 2);
    let shot = renderer
        .capture_extended(&list, size.0, size.1, 2.)
        .expect("a picture");
    let mut bytes = b"BM".to_vec();
    let length = 54 + shot.rgba.len() as u32;
    for word in [length, 0, 54, 40, shot.width, shot.height] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend([1, 0, 32, 0]);
    bytes.extend([0; 24]);
    for row in shot.rgba.chunks(shot.width as usize * 4).rev() {
        for pixel in row.chunks(4) {
            bytes.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    std::fs::write(file, bytes).expect("the picture is written");
}

fn gpu_renderer() -> surface_wgpu::Renderer {
    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(surface_wgpu::Renderer::request(&instance, None)).expect("a GPU");
    let mut renderer = pollster::block_on(surface_wgpu::Renderer::new(
        &adapter,
        wgpu::TextureFormat::Rgba8Unorm,
    ))
    .expect("a renderer");
    for font in rusterm::fonts() {
        renderer.text.add_shared_font(Arc::new(font));
    }
    for path in rusterm::system_fallback_font_paths() {
        let _ = renderer.text.add_font_file(path);
    }
    renderer
}

/// A question of Claude Code can be longer than one that an agent writes for
/// `rusterm ask`.
#[test]
fn the_hook_takes_longer_texts_than_the_command() {
    let mut window = Window::open();
    let caller = window.caller();
    let text = |length: usize| {
        "Which way? "
            .chars()
            .cycle()
            .take(length)
            .collect::<String>()
    };
    let with = |question: usize, about: usize| {
        let mut input = tea();
        input["questions"][0]["question"] = json!(text(question));
        input["questions"][0]["options"][0]["description"] = json!(text(about));
        hook_input("AskUserQuestion", input).to_string()
    };
    for (question, about) in [(601, 10), (10, 301)] {
        let hook = caller.hook(&[], &with(question, about));
        says_nothing(&mut window, hook, "too long");
    }
    let hook = caller.hook(&[], &with(600, 300));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    if let Some(folder) = std::env::var_os("RUSTERM_TEST_PICTURES") {
        window.harness.resize(900., 600.);
        window.harness.settle(Duration::from_millis(100), LIMIT);
        let file = PathBuf::from(folder).join("long-question-900.bmp");
        picture(&mut window, (900., 600.), &file);
    }
    window.press("ask-option-0");
    window.press("ask-send");
    window.answer_of(hook);

    let labels = [option("One"), option("Two")];
    let long = json!({"name": "A", "question": text(301), "options": labels});
    let asked = caller.ask(&[], &call(&[long]));
    let (code, _, err) = window.end_of(asked);
    assert_eq!(code, 1, "{err}");
}

/// Auto-Ask may look at a tab again when its question went back to the agent,
/// which asks on its own screen then (#468).
#[test]
fn a_question_that_went_back_is_no_panel_for_rustermd() {
    let (daemon, socket, asking) = daemon_that_hears("back");
    let mut window = Window::on(Arc::new(rusterm::notify::NoopNotifier), socket);
    let caller = window.caller();
    hears(&mut window, &asking, &[]);
    let hook = caller.hook(
        &["--timeout", "3"],
        &hook_input("AskUserQuestion", tea()).to_string(),
    );
    hears(&mut window, &asking, &[caller.session]);
    says_nothing(&mut window, hook, "late");
    window.open_questions();
    window.shows("ask-notice");
    hears(&mut window, &asking, &[]);
    daemon.shutdown();
}

/// Of two questions in one notice, one went back and one did not: the notice
/// says what is true for both.
#[test]
fn a_notice_of_two_questions_says_went_back_only_when_both_did() {
    let mut window = Window::open();
    let caller = window.caller();
    let mut first = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    let hook = caller.hook(
        &["--timeout", "3"],
        &hook_input("AskUserQuestion", tea()).to_string(),
    );
    // The second one is in the line. The first one goes, and then the second.
    let_pass(&mut window, Duration::from_millis(800));
    first.kill().expect("the caller ends");
    first.wait().expect("the caller ends");
    says_nothing(&mut window, hook, "late");
    window.until("the question", |w| !w.has("ask-panel"));
    let said = window.texts();
    assert!(said.contains("no longer waits"), "{said}");
    assert!(!said.contains("went back to the agent"), "{said}");
}

/// Claude Code ends its hook with a signal to the script, and a script that is
/// killed can tell its program nothing. The program ends when it has no parent.
#[test]
fn a_program_whose_script_is_gone_takes_its_question_with_it() {
    let mut window = Window::open();
    let caller = window.caller();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/hooks/ask");
    let mut opened = false;
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let mut command = Command::new("/bin/sh");
        command.alone();
        caller.environment(&mut command);
        command.arg(&script).env("RUSTERM_ASK_HOOK", BIN);
        let input = hook_input("AskUserQuestion", tea()).to_string();
        let mut run = start(&mut command, &input);
        // After dismissing the first notice on a pure Shell tab, inspector_page
        // stays Questions while inspector-questions unmounts, so waiting-dot stays hidden.
        if !opened {
            window.shows("inspector-waiting-dot");
            window.open_questions();
            opened = true;
        }
        window.until("hook prompt", |w| {
            w.has("ask-panel") && w.texts().contains("Tea or coffee?")
        });
        // To the script alone.
        // SAFETY: the id of a child of this test.
        unsafe { libc::kill(run.id() as libc::pid_t, signal) };
        run.wait().expect("the script");
        window.gone("ask-panel");
        window.shows("ask-notice");
        window.press("ask-notice-dismiss");
    }
}

/// A script that is killed right after it started the program leaves it with no
/// parent before the program has looked (second review of #486).
#[test]
fn a_program_that_starts_without_a_parent_asks_nothing() {
    let mut window = Window::open();
    let caller = window.caller();
    let folder = PathBuf::from(format!("/tmp/rt-ask-orphan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let (input, out, id_file) = (folder.join("in"), folder.join("out"), folder.join("id"));
    std::fs::write(&input, hook_input("AskUserQuestion", tea()).to_string()).unwrap();
    let mut command = Command::new("/bin/sh");
    command.alone();
    caller.environment(&mut command);
    // The first shell ends at once. The second one becomes the program later.
    let later = format!(
        "sleep 1; echo $$ > '{}'; exec '{BIN}' ask-hook claude < '{}' > '{}'",
        id_file.display(),
        input.display(),
        out.display()
    );
    command.args(["-c", "/bin/sh -c \"$1\" >/dev/null 2>&1 &", "sh", &later]);
    assert!(command.status().expect("the first shell").success());
    let deadline = Instant::now() + LIMIT;
    let id = loop {
        let written = std::fs::read_to_string(&id_file).unwrap_or_default();
        if let Ok(id) = written.trim().parse::<libc::pid_t>() {
            break id;
        }
        assert!(Instant::now() < deadline, "the program did not start");
        window.harness.take_wake(Duration::from_millis(20));
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    // SAFETY: signal 0 only asks whether the process is there.
    while unsafe { libc::kill(id, 0) } == 0 {
        window.harness.take_wake(Duration::from_millis(10));
        window.harness.draw();
        let asks = window.has("ask-panel");
        if asks || Instant::now() > deadline {
            // SAFETY: the program that this test started.
            unsafe { libc::kill(id, libc::SIGKILL) };
            panic!("the program asks or does not end; panel: {asks}");
        }
    }
    assert_eq!(std::fs::read_to_string(&out).expect("its output"), "");
    let _ = std::fs::remove_dir_all(&folder);
}

fn three_questions() -> Value {
    let mut timing = question(
        "Timing",
        "When should notifications fire?",
        &["Waiting", "Done", "Failed"],
    );
    timing["multiple"] = json!(true);
    call(&[
        question(
            "Scope",
            "Which tabs need notifications?",
            &["Background", "All", "Pinned"],
        ),
        timing,
        question(
            "Detail",
            "How much detail to show?",
            &["Tab and status", "Event only", "Include workspace"],
        ),
    ])
}

fn key_raw(window: &mut Window, press: KeyPress) {
    window
        .harness
        .runtime_mut()
        .key(&press)
        .expect("the key is taken");
    window.harness.draw();
}

#[test]
fn arrow_up_down_moves_within_question_and_left_right_switches_questions_with_immediate_enter() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    window.key(Key::Character("j".into()), command_j());
    assert_eq!(window.focused().as_deref(), Some("ask-option-0"));

    // ArrowLeft stops at Q1 without auto-filling.
    window.key(Key::ArrowLeft, Modifiers::default());
    assert!(window.texts().contains("Which tabs need notifications?"));

    // ArrowDown / ArrowUp move within Q1 only (never switch questions).
    window.key(Key::ArrowDown, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    window.key(Key::ArrowDown, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-2"));
    window.key(Key::ArrowUp, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    assert!(window.texts().contains("Which tabs need notifications?"));

    // Draft own answer + focus index survive ArrowRight -> ArrowRight -> ArrowLeft -> ArrowLeft.
    write_own(&mut window, "Custom scope");
    // All arrows stay inside the own-answer field (never jump to options).
    window.key(Key::ArrowUp, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-own"));
    // Return focus to options via Cmd+J (restores remembered option 1).
    window.key(Key::Character("j".into()), command_j());
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));

    window.key(Key::ArrowRight, Modifiers::default());
    assert!(window.texts().contains("When should notifications fire?"));
    window.key(Key::ArrowRight, Modifiers::default());
    assert!(window.texts().contains("How much detail to show?"));
    // ArrowRight stops at Q3 (never opens review or submits).
    window.key(Key::ArrowRight, Modifiers::default());
    assert!(window.texts().contains("How much detail to show?"));
    assert!(!window.has("ask-row-0"));

    // Switch back to Q1: custom text and remembered option focus (option 1) stay.
    window.key(Key::ArrowLeft, Modifiers::default());
    window.key(Key::ArrowLeft, Modifiers::default());
    assert!(window.texts().contains("Which tabs need notifications?"));
    assert!(window.texts().contains("Custom scope"));
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    window.press("ask-close");
    window.press("ask-stop-confirm");
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "not_answered", "reason": "stopped", "next": STOPPED_NEXT})
    );
    window.gone("ask-panel");

    // Fresh call: test ArrowRight + immediate Enter (0ms wait) on Q2, ArrowDown + immediate Enter on Q3,
    // and missing-answer jump-back to unanswered Q1!
    let asked = caller.ask(&[], &three_questions());
    window.until("fresh three_questions", |w| {
        w.has("ask-panel") && w.texts().contains("Which tabs need notifications?")
    });
    window.key(Key::Character("j".into()), command_j());
    key_raw(
        &mut window,
        KeyPress::new(Key::ArrowRight, Modifiers::default()),
    );
    key_raw(&mut window, KeyPress::new(Key::Enter, Modifiers::default()));
    window.harness.settle(Duration::from_millis(50), LIMIT);
    window.harness.draw();
    assert!(
        window.texts().contains("How much detail to show?"),
        "ArrowRight followed immediately by Enter must not be swallowed"
    );

    // Immediately ArrowDown + Enter on Q3 -> picks option 1, sees Q1 is unanswered, jumps back to Q1!
    key_raw(
        &mut window,
        KeyPress::new(Key::ArrowDown, Modifiers::default()),
    );
    key_raw(&mut window, KeyPress::new(Key::Enter, Modifiers::default()));
    window.harness.settle(Duration::from_millis(50), LIMIT);
    window.harness.draw();
    assert!(
        !window.has("ask-row-0") && window.texts().contains("Which tabs need notifications?"),
        "Answering Q3 with Q1 missing must jump back to Q1"
    );

    // Wait past the post-Enter guard from Q3's Enter, then fill Q1 (option 0) -> ArrowRight to Q3 -> Enter -> Review!
    let_pass(&mut window, Duration::from_millis(250));
    window.key(Key::Enter, Modifiers::default());
    window.key(Key::ArrowRight, Modifiers::default());
    window.key(Key::Enter, Modifiers::default());
    window.shows("ask-row-2");
    let_pass(&mut window, Duration::from_millis(250));
    window.key(Key::Enter, Modifiers::default());
    let answer = window.answer_of(asked);
    assert_eq!(
        answer,
        answered(json!([
            {"name": "Scope", "chosen": ["Background"], "own": null},
            {"name": "Timing", "chosen": ["Waiting"], "own": null},
            {"name": "Detail", "chosen": ["Event only"], "own": null},
        ]))
    );
}

#[test]
fn multiple_choice_enter_adds_focused_item_without_clearing_and_next_keeps_existing() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    window.key(Key::Character("j".into()), command_j());
    // Wait past the 220ms entry guard armed by ⌘J before testing Q1 Enter advance.
    let_pass(&mut window, Duration::from_millis(260));
    // Q1: Enter picks option 0 and advances to Q2.
    window.key(Key::Enter, Modifiers::default());
    assert!(window.texts().contains("When should notifications fire?"));

    // Toggle option 0 via native Key::Space (down + up), focus unchecked option 1 via ArrowDown, press Enter:
    // adds option 1 without removing option 0, and advances to Q3!
    press_and_release_space(&mut window);
    window.key(Key::ArrowDown, Modifiers::default());
    window.key(Key::Enter, Modifiers::default());
    assert!(window.texts().contains("How much detail to show?"));

    // Go back to Q2 via ArrowLeft, focus unchecked option 2, click Next (ask-send):
    // must keep [Waiting, Done] and NOT add option 2 (Failed).
    window.key(Key::ArrowLeft, Modifiers::default());
    window.key(Key::ArrowDown, Modifiers::default());
    assert_eq!(window.focused().as_deref(), Some("ask-option-2"));
    window.press("ask-send");
    assert!(window.texts().contains("How much detail to show?"));

    // Q3 -> Review -> Send answers.
    window.press("ask-option-0");
    window.shows("ask-row-2");
    window.press("ask-send");
    let answer = window.answer_of(asked);
    assert_eq!(
        answer["answers"][1],
        json!({"name": "Timing", "chosen": ["Waiting", "Done"], "own": null})
    );
}

#[test]
fn review_edit_locks_step_switching_and_cancel_restores_picks_and_own_and_blocks_repeat_enter() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    // Answer all 3 questions with multi-choice picks + own answer on Q2.
    window.press("ask-option-0");
    window.press("ask-option-0");
    write_own(&mut window, "Keep original note");
    window.press("ask-send");
    window.press("ask-option-0");
    window.shows("ask-row-2");

    // Edit Q2 from Review.
    window.press("ask-row-1");
    window.shows("ask-cancel");
    assert!(window.texts().contains("When should notifications fire?"));

    // Step tabs and ArrowLeft/ArrowRight are locked during review edit mode.
    window.key(Key::ArrowLeft, Modifiers::default());
    assert!(
        window.texts().contains("When should notifications fire?"),
        "ArrowLeft must stay locked during review edit"
    );
    let _ = window.harness.runtime_mut().activate("ask-tab-0");
    window.harness.draw();
    assert!(
        window.texts().contains("When should notifications fire?"),
        "Top step tab must stay locked during review edit"
    );

    // Mutate picks and own answer, then press Cancel -> restores both!
    window.press("ask-option-0"); // uncheck Waiting
    window.press("ask-option-2"); // check Failed
    write_own(&mut window, "Temporary edit");
    window.press("ask-cancel");
    window.shows("ask-row-2");
    let texts = window.texts();
    assert!(
        texts.contains("Waiting, Keep original note"),
        "Cancel must restore both original picks and own answer: {texts}"
    );

    // Held Enter repeat on Review must NOT submit.
    let_pass(&mut window, Duration::from_millis(250));
    key_raw(
        &mut window,
        KeyPress::new(Key::Enter, Modifiers::default()).with_repeat(true),
    );
    assert!(
        window.has("ask-panel"),
        "Held Enter repeat must not submit Review"
    );

    // Real single Enter on focused Send answers submits.
    window.key(Key::Enter, Modifiers::default());
    let answer = window.answer_of(asked);
    assert_eq!(
        answer["answers"][1],
        json!({"name": "Timing", "chosen": ["Waiting"], "own": "Keep original note"})
    );
}

fn live_bounds(window: &Window, id: &str) -> surface::Rect {
    let runtime = window.harness.runtime();
    let node = runtime.dom().by_id(id).unwrap_or_else(|| panic!("no {id}"));
    runtime.computed().expect("a layout").nodes[node.index()].bounds
}

fn pointer_event(
    window: &mut Window,
    phase: surface_app::PointerPhase,
    pos: (f32, f32),
    count: u8,
) {
    let runtime = window.harness.runtime_mut();
    let bounds = surface::Rect::new(pos.0 - 10., pos.1 - 10., 20., 20.);
    let _ = runtime.dispatch_pointer_input(surface_app::PointerInput {
        phase,
        button: Some(surface_app::PointerButton::Primary),
        position: pos,
        bounds,
        modifiers: Modifiers::default(),
        click_count: count,
    });
    runtime.flush().expect("flush pointer");
    window.harness.draw();
}

fn click_at(window: &mut Window, pos: (f32, f32), count: u8) {
    pointer_event(window, surface_app::PointerPhase::Down, pos, count);
    pointer_event(window, surface_app::PointerPhase::Up, pos, 0);
}

#[test]
fn same_spot_rapid_double_click_is_blocked_while_different_spot_works_immediately() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    let opt0 = live_bounds(&window, "ask-option-0");
    let opt1 = live_bounds(&window, "ask-option-1");
    let pos0 = (opt0.x + opt0.width / 2., opt0.y + opt0.height / 2.);
    let pos1 = (opt1.x + opt1.width / 2., opt1.y + opt1.height / 2.);

    // Click option 0 on Q1 -> advances to Q2.
    click_at(&mut window, pos0, 1);
    assert!(window.texts().contains("When should notifications fire?"));

    // Confirm the second click truly lands inside Q2's operable options (not blank space).
    let q2_opt0 = live_bounds(&window, "ask-option-0");
    let q2_opt1 = live_bounds(&window, "ask-option-1");
    assert!(
        q2_opt0.contains(pos0.0, pos0.1),
        "pos0 {pos0:?} must hit Q2 ask-option-0 {q2_opt0:?}"
    );
    assert!(
        q2_opt1.contains(pos1.0, pos1.1),
        "pos1 {pos1:?} must hit Q2 ask-option-1 {q2_opt1:?}"
    );

    // Immediate same-spot second click at pos0 -> must be blocked (option 0 stays unchecked).
    click_at(&mut window, pos0, 2);
    assert!(
        window.texts().contains("0 chosen"),
        "Same-spot rapid double-click must be blocked: {}",
        window.texts()
    );

    // Immediate different-spot click at pos1 -> must work immediately (1 chosen)!
    click_at(&mut window, pos1, 1);
    assert!(
        window.texts().contains("1 chosen"),
        "Different-spot click must work immediately: {}",
        window.texts()
    );

    // After the double-click window passes, clicking pos0 toggles option 0 ON.
    let_pass(&mut window, Duration::from_millis(420));
    click_at(&mut window, pos0, 1);
    assert!(
        window.texts().contains("2 chosen"),
        "Click at pos0 after guard window must work: {}",
        window.texts()
    );

    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

#[test]
fn same_spot_double_click_guards_back_cancel_review_tabs_next_and_ignores_stale_coords() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    // 1. Rapid double-click on Back from Q3 must NOT jump two questions to Q1.
    window.press("ask-option-0"); // Q1 -> Q2
    window.press("ask-option-0"); // Q2 pick
    window.press("ask-send"); // Q2 -> Q3
    window.shows("ask-back");
    let back = live_bounds(&window, "ask-back");
    let back_pos = (back.x + back.width / 2., back.y + back.height / 2.);
    click_at(&mut window, back_pos, 1);
    assert!(window.texts().contains("When should notifications fire?"));
    let q2_back = live_bounds(&window, "ask-back");
    assert!(
        q2_back.contains(back_pos.0, back_pos.1),
        "second Back click {back_pos:?} must land on Q2 ask-back {q2_back:?}"
    );
    click_at(&mut window, back_pos, 2);
    assert!(
        window.texts().contains("When should notifications fire?"),
        "Rapid double-click on Back must not jump from Q3 to Q1: {}",
        window.texts()
    );

    // Wait past guard, answer Q3, enter Review.
    let_pass(&mut window, Duration::from_millis(420));
    window.press("ask-send"); // Q2 -> Q3
    window.press("ask-option-0"); // Q3 -> Review
    window.shows("ask-row-2");

    // 2. Rapid double-click on Review row 0 must NOT pick/advance Q1.
    let row0 = live_bounds(&window, "ask-row-0");
    let row0_pos = (row0.x + row0.width / 2., row0.y + row0.height / 2.);
    click_at(&mut window, row0_pos, 1);
    window.shows("ask-cancel");
    assert!(window.texts().contains("Which tabs need notifications?"));
    let q1_hit = (0..3)
        .map(|i| live_bounds(&window, &format!("ask-option-{i}")))
        .any(|r| r.contains(row0_pos.0, row0_pos.1));
    assert!(
        q1_hit,
        "row0_pos {row0_pos:?} must hit an operable Q1 option for a meaningful double-click check"
    );
    click_at(&mut window, row0_pos, 2);
    assert!(
        window.texts().contains("Which tabs need notifications?") && window.has("ask-cancel"),
        "Rapid double-click on review row 0 must not immediately pick/exit edit mode: {}",
        window.texts()
    );

    // 3. Rapid double-click on Cancel must return to Review and NOT click Review's Back button.
    let cancel = live_bounds(&window, "ask-cancel");
    let cancel_pos = (cancel.x + cancel.width / 2., cancel.y + cancel.height / 2.);
    click_at(&mut window, cancel_pos, 1);
    window.shows("ask-row-2");
    let rev_back = live_bounds(&window, "ask-back");
    assert!(
        rev_back.contains(cancel_pos.0, cancel_pos.1),
        "second Cancel click {cancel_pos:?} must land on Review ask-back {rev_back:?}"
    );
    click_at(&mut window, cancel_pos, 2);
    assert!(
        window.has("ask-row-2"),
        "Rapid double-click on Cancel must stay on Review: {}",
        window.texts()
    );

    // 4. Rapid double-click on top tab ask-tab-0 from Review must not immediately re-exit.
    let_pass(&mut window, Duration::from_millis(420));
    let tab0 = live_bounds(&window, "ask-tab-0");
    let tab0_pos = (tab0.x + tab0.width / 2., tab0.y + tab0.height / 2.);
    click_at(&mut window, tab0_pos, 1);
    window.shows("ask-cancel");
    click_at(&mut window, tab0_pos, 2);
    assert!(
        window.texts().contains("Which tabs need notifications?") && window.has("ask-cancel"),
        "Rapid double-click on top tab from Review must stay in edit mode"
    );
    window.press("ask-cancel");
    window.shows("ask-row-2");
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // 5. Rapid double-click on Next (ask-send) from Q2 -> Review must NOT submit Review.
    let mut multi_q2 = question(
        "Timing",
        "When should notifications fire?",
        &["Waiting", "Done", "Failed"],
    );
    multi_q2["multiple"] = json!(true);
    let asked = caller.ask(
        &[],
        &call(&[
            question("Scope", "Which tabs?", &["Background", "All"]),
            multi_q2,
        ]),
    );
    window.shows("ask-panel");
    window.press("ask-option-0"); // Q1 -> Q2
    window.press("ask-option-0"); // Q2 pick
    let next_btn = live_bounds(&window, "ask-send");
    let next_pos = (
        next_btn.x + next_btn.width / 2.,
        next_btn.y + next_btn.height / 2.,
    );
    click_at(&mut window, next_pos, 1);
    window.shows("ask-row-1");
    let send_btn = live_bounds(&window, "ask-send");
    assert!(
        send_btn.contains(next_pos.0, next_pos.1),
        "second Next click {next_pos:?} must hit Review ask-send {send_btn:?}"
    );
    click_at(&mut window, next_pos, 2);
    assert!(
        window.has("ask-panel") && window.has("ask-row-1"),
        "Rapid double-click on Next must not immediately submit Review"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // 6. Stale coordinates: non-transitioning click or cancelled drag followed by
    // keyboard transition must NOT block an immediate pointer click at the same spot.
    let asked = caller.ask(&[], &three_questions());
    // Questions page is already open here, so wait directly for the prompt.
    window.until("stale coords Q1", |w| {
        w.has("ask-panel") && w.texts().contains("Which tabs need notifications?")
    });
    window.press("ask-option-0"); // Q1 -> Q2
    let_pass(&mut window, Duration::from_millis(420));
    let opt0 = live_bounds(&window, "ask-option-0");
    let pos0 = (opt0.x + opt0.width / 2., opt0.y + opt0.height / 2.);
    click_at(&mut window, pos0, 1); // multi-choice toggle (no step transition!)
    assert!(window.texts().contains("1 chosen"));
    // Advance to Q3 via keyboard Enter on ask-send (NOT pointer).
    focus_id(&mut window, "ask-send");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert!(window.texts().contains("How much detail to show?"));
    let q3_opt0 = live_bounds(&window, "ask-option-0");
    assert!(q3_opt0.contains(pos0.0, pos0.1));
    // Immediate click at pos0 on Q3 MUST work (not blocked by stale coords from Q2)!
    click_at(&mut window, pos0, 1);
    assert!(
        window.has("ask-row-2"),
        "Click at pos0 after keyboard transition must work immediately"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // Cancelled drag (down on Q1 opt0, up outside) + keyboard ArrowRight -> immediate click on Q2 opt0 works.
    let asked = caller.ask(&[], &three_questions());
    window.until("cancelled drag Q1", |w| {
        w.has("ask-panel") && w.texts().contains("Which tabs need notifications?")
    });
    let opt0 = live_bounds(&window, "ask-option-0");
    let pos0 = (opt0.x + opt0.width / 2., opt0.y + opt0.height / 2.);
    pointer_event(&mut window, surface_app::PointerPhase::Down, pos0, 1);
    pointer_event(&mut window, surface_app::PointerPhase::Up, (10., 10.), 0);
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(window.texts().contains("When should notifications fire?"));
    let q2_opt0 = live_bounds(&window, "ask-option-0");
    assert!(q2_opt0.contains(pos0.0, pos0.1));
    click_at(&mut window, pos0, 1);
    assert!(
        window.texts().contains("1 chosen"),
        "Click after cancelled drag + ArrowRight must work immediately"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

#[test]
fn held_pointer_or_space_across_question_switch_does_not_activate_new_question() {
    let mut window = Window::open();
    let caller = window.caller();
    // Both Q1 and Q2 are single-choice (same Role::Radio and same ask-option-0 ID).
    let two_single = call(&[
        question("First", "First single choice?", &["Alpha", "Beta"]),
        question("Second", "Second single choice?", &["Gamma", "Delta"]),
    ]);
    let asked = caller.ask(&[], &two_single);
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    // 1. Hold pointer down on Q1 ask-option-0 -> ArrowRight to Q2 -> release at same pos.
    let opt0 = live_bounds(&window, "ask-option-0");
    let pos0 = (opt0.x + opt0.width / 2., opt0.y + opt0.height / 2.);
    pointer_event(&mut window, surface_app::PointerPhase::Down, pos0, 1);
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(window.texts().contains("Second single choice?"));
    let q2_opt0 = live_bounds(&window, "ask-option-0");
    assert!(q2_opt0.contains(pos0.0, pos0.1));
    pointer_event(&mut window, surface_app::PointerPhase::Up, pos0, 0);
    assert!(
        window.texts().contains("Second single choice?") && !window.has("ask-row-0"),
        "Releasing pointer held from Q1 onto Q2 must NOT select Q2: {}",
        window.texts()
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // 2. Space cross-question release on single-choice Q1 -> advances to Q2 -> release does NOT pick Q2.
    let asked = caller.ask(&[], &two_single);
    window.until("second single pair", |w| {
        w.has("ask-panel") && w.texts().contains("First single choice?")
    });
    window.key(Key::Character("j".into()), command_j());
    // Wait past the 220ms entry guard armed by ⌘J before pressing Space on Q1.
    let_pass(&mut window, Duration::from_millis(260));
    stroke_key(
        &mut window,
        Key::Space,
        Some(" "),
        Modifiers::default(),
        false,
    );
    assert!(window.texts().contains("Second single choice?"));
    release_key(&mut window, Key::Space);
    assert!(
        window.texts().contains("Second single choice?") && !window.has("ask-row-0"),
        "Releasing Space held from Q1 onto Q2 must NOT pick Q2"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // 3. Space on multi-choice Q1 -> ArrowRight to Q2 -> release does NOT toggle Q2.
    let mut m1 = question("M1", "Multi one?", &["A", "B"]);
    m1["multiple"] = json!(true);
    let mut m2 = question("M2", "Multi two?", &["C", "D"]);
    m2["multiple"] = json!(true);
    let asked = caller.ask(&[], &call(&[m1, m2]));
    window.until("multi pair", |w| {
        w.has("ask-panel") && w.texts().contains("Multi one?")
    });
    window.key(Key::Character("j".into()), command_j());
    stroke_key(
        &mut window,
        Key::Space,
        Some(" "),
        Modifiers::default(),
        false,
    );
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(window.texts().contains("Multi two?"));
    release_key(&mut window, Key::Space);
    assert!(
        window.texts().contains("0 chosen"),
        "Releasing Space held from multi Q1 onto multi Q2 must NOT toggle Q2"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // 4. Native Space-on-release button (ask-tab-0 on Q1 -> ArrowRight to Q2 -> release)
    // must NOT activate Q2's ask-tab-0 and jump back to Q1.
    let asked = caller.ask(&[], &two_single);
    window.until("tab-0 release pair", |w| {
        w.has("ask-panel") && w.texts().contains("First single choice?")
    });
    focus_id(&mut window, "ask-tab-0");
    stroke_key(
        &mut window,
        Key::Space,
        Some(" "),
        Modifiers::default(),
        false,
    );
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(window.texts().contains("Second single choice?"));
    release_key(&mut window, Key::Space);
    assert!(
        window.texts().contains("Second single choice?"),
        "Releasing Space held on ask-tab-0 across question switch must NOT jump back to Q1"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

#[test]
fn held_enter_repeat_after_submit_does_not_reach_terminal() {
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
    let caller = window.caller();
    window.rpc(
        "tab.send",
        json!({
            "session_id": caller.session,
            "text": "sh -c 'n=0; echo READY; while IFS= read -r _; do n=$((n+1)); echo GOT-ENTER-$n; done'",
        }),
    );
    wait_line(&mut window, &caller, "READY");

    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.press("ask-option-0");
    assert_eq!(window.focused().as_deref(), Some("ask-send"));
    let_pass(&mut window, Duration::from_millis(250));

    // Submit with Enter (as if user keeps holding Enter across panel close).
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    window.answer_of(asked);
    window.gone("ask-panel");
    let term_id = format!("terminal-input-{}", caller.session);
    window.until("terminal focus", |w| {
        w.focused().as_deref() == Some(term_id.as_str())
    });

    // Immediately send 3 held Enter repeats -> must NOT reach terminal.
    for _ in 0..3 {
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    }
    let_pass(&mut window, Duration::from_millis(300));
    assert!(
        !window
            .screen(&caller)
            .lines()
            .any(|l| l.trim() == "GOT-ENTER-1"),
        "Held Enter repeats right after submit must not reach terminal: {}",
        window.screen(&caller)
    );

    // Normal non-repeat Enter and subsequent held Enter repeats in terminal MUST still work.
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    wait_line(&mut window, &caller, "GOT-ENTER-1");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    wait_line(&mut window, &caller, "GOT-ENTER-2");
}

#[test]
fn options_stack_vertically_on_wide_windows_with_compact_rows_and_shortcut_hints() {
    let font_size = |window: &Window, id: &str| {
        let dom = window.harness.runtime().dom();
        let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
        dom.get(node).expect("node").style().font_size
    };

    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    for size in [(1200., 800.), (900., 600.)] {
        window.harness.resize(size.0, size.1);
        window.open_questions();
        let bounds = measured(&mut window, size);
        let o0 = bounds(&window, "ask-option-0");
        let o1 = bounds(&window, "ask-option-1");
        let o2 = bounds(&window, "ask-option-2");
        assert!(
            o1.y >= o0.y + o0.height - 1. && o2.y >= o1.y + o1.height - 1.,
            "{size:?}: Options must stack vertically: {o0:?}, {o1:?}, {o2:?}"
        );
        assert!(
            o0.height >= 42. && o1.height >= 42. && o2.height >= 42.,
            "{size:?}: Each option row must be at least 42px tall: {o0:?}, {o1:?}, {o2:?}"
        );
        // Inside the 320px Inspector, descriptions always wrap cleanly below labels (#501).
        let lbl = bounds(&window, "ask-option-0-label");
        let desc = bounds(&window, "ask-option-0-desc");
        assert!(
            desc.y >= lbl.y + lbl.height - 1.,
            "{size:?}: Option description must wrap below its label inside Inspector: lbl={lbl:?}, desc={desc:?}"
        );
        assert_eq!(font_size(&window, "ask-question"), 15., "{size:?}");
        assert_eq!(font_size(&window, "ask-option-0-label"), 13., "{size:?}");
        assert_eq!(font_size(&window, "ask-option-0-desc"), 12., "{size:?}");
        let t0 = bounds(&window, "ask-tab-0");
        let t1 = bounds(&window, "ask-tab-1");
        assert!(
            (t0.y - t1.y).abs() < 2.,
            "{size:?}: Question tabs must stay horizontal: {t0:?}, {t1:?}"
        );
    }
    let texts = window.texts();
    assert!(
        texts.contains("Options") && texts.contains("Switch"),
        "{texts}"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // Verify long descriptions genuinely wrap on both narrow and wide widths.
    let long_desc = "It keeps the accounts that exist and needs a second screen for people who \
                     sign in for the first time, which takes a few days more to build and test.";
    let long_q = call(&[json!({
        "name": "Way",
        "question": "Which approach should we take?",
        "options": [
            {"label": "Way number 1 with a longer label", "description": long_desc},
            {"label": "Way number 2 with a longer label", "description": long_desc},
        ]
    })]);
    let asked_long = caller.ask(&[], &long_q);
    window.until("long question", |w| {
        w.has("ask-panel") && w.texts().contains("Which approach should we take?")
    });
    for size in [(900., 600.), (1200., 800.)] {
        window.harness.resize(size.0, size.1);
        window.open_questions();
        let bounds = measured(&mut window, size);
        let o0 = bounds(&window, "ask-option-0");
        let o1 = bounds(&window, "ask-option-1");
        let desc = bounds(&window, "ask-option-0-desc");
        assert!(
            o1.y >= o0.y + o0.height - 1.,
            "{size:?}: Long options must stack vertically: {o0:?}, {o1:?}"
        );
        assert!(
            o0.height > 60.,
            "{size:?}: Long option must be taller than 60px: {o0:?}, desc={desc:?}"
        );
        assert!(
            desc.height > 24.,
            "{size:?}: Long description must wrap to multiple lines: {desc:?}"
        );
    }
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked_long);
    window.gone("ask-panel");
}

#[test]
fn modified_enter_and_space_do_not_bypass_guards_or_submit() {
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    let alt = Modifiers {
        alt: true,
        ..Modifiers::default()
    };
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    let meta = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    let send_all_modified = |window: &mut Window, include_meta: bool| {
        let mut mods = vec![shift, alt, control];
        if include_meta {
            mods.push(meta);
        }
        for m in mods {
            stroke_key(window, Key::Enter, None, m, false);
            stroke_key(window, Key::Space, Some(" "), m, false);
            release_key(window, Key::Space);
        }
    };

    let mut window = Window::open();
    let caller = window.caller();

    // 1. Single-choice option: modified Enter/Space must not pick or advance.
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    window.key(Key::Character("j".into()), command_j());
    assert_eq!(window.focused().as_deref(), Some("ask-option-0"));
    stroke_key(&mut window, Key::Enter, None, shift, false);
    stroke_key(&mut window, Key::Space, Some(" "), shift, false);
    release_key(&mut window, Key::Space);
    assert!(
        window.texts().contains("Which tabs need notifications?"),
        "Shift+Enter / Shift+Space on option must not pick or advance"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // 2. Single-question Answer (ask-send): modified Enter/Space must not submit inside or after guard.
    let asked = caller.ask(&[], &login());
    window.until("single-question login", |w| {
        w.has("ask-panel") && w.texts().contains("Which sign-in?")
    });
    window.press("ask-option-0");
    assert_eq!(window.focused().as_deref(), Some("ask-send"));
    send_all_modified(&mut window, true);
    assert!(
        window.has("ask-panel"),
        "modified Enter/Space must not bypass single-question guard"
    );
    let_pass(&mut window, Duration::from_millis(250));
    send_all_modified(&mut window, true);
    assert!(
        window.has("ask-panel"),
        "modified Enter/Space must not submit single-question Answer after guard"
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert_eq!(
        window.answer_of(asked)["answers"][0]["chosen"],
        json!(["Google"])
    );

    // 3. Multi-question Review (ask-send): modified Enter/Space must not submit inside or after guard.
    let asked = caller.ask(&[], &three_questions());
    window.until("review three_questions", |w| {
        w.has("ask-panel") && w.texts().contains("Which tabs need notifications?")
    });
    window.press("ask-option-0");
    window.press("ask-option-0");
    window.press("ask-send");
    window.press("ask-option-0");
    window.shows("ask-row-2");
    assert_eq!(window.focused().as_deref(), Some("ask-send"));
    send_all_modified(&mut window, false);
    assert!(
        window.has("ask-panel") && window.has("ask-row-2"),
        "modified Enter/Space must not bypass Review guard"
    );
    let_pass(&mut window, Duration::from_millis(250));
    send_all_modified(&mut window, false);
    assert!(
        window.has("ask-panel") && window.has("ask-row-2"),
        "modified Enter/Space must not submit Review after guard"
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert_eq!(window.answer_of(asked)["result"], "answered");
}

#[test]
fn held_enter_and_space_on_fold_close_and_send_do_not_leak_to_terminal() {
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
    let caller = window.caller();
    let term_id = format!("terminal-input-{}", caller.session);
    window.rpc(
        "tab.send",
        json!({
            "session_id": caller.session,
            "text": "sh -c 'n=0; echo READY; while IFS= read -r line; do n=$((n+1)); echo \"LINE-$n:[$line]\"; done'",
        }),
    );
    wait_line(&mut window, &caller, "READY");

    // 1. Fold via held Enter -> trailing repeats must not reach terminal; normal Enter still works.
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    focus_id(&mut window, "ask-fold");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    window.shows("ask-open");
    window.until("terminal focus after fold", |w| {
        w.focused().as_deref() == Some(term_id.as_str())
    });
    for _ in 0..3 {
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    }
    let_pass(&mut window, Duration::from_millis(250));
    assert!(
        !window.screen(&caller).contains("LINE-1:"),
        "held Enter after ask-fold must not reach terminal: {}",
        window.screen(&caller)
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    wait_line(&mut window, &caller, "LINE-1:[]");

    // 2. Close via held Enter -> first Enter opens confirmation focused on Keep;
    //    Enter on Tell it to stop sends `stopped`, and trailing repeats must not reach terminal.
    window.press("ask-open");
    window.shows("ask-close");
    focus_id(&mut window, "ask-close");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    window.shows("ask-stop-bar");
    assert_eq!(window.focused().as_deref(), Some("ask-stop-keep"));
    focus_id(&mut window, "ask-stop-confirm");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "not_answered", "reason": "stopped", "next": STOPPED_NEXT})
    );
    window.until("terminal focus after close", |w| {
        w.focused().as_deref() == Some(term_id.as_str())
    });
    for _ in 0..3 {
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    }
    let_pass(&mut window, Duration::from_millis(250));
    assert!(
        !window.screen(&caller).contains("LINE-2:"),
        "held Enter after ask-close must not reach terminal: {}",
        window.screen(&caller)
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    wait_line(&mut window, &caller, "LINE-2:[]");

    // 3. Space on ask-fold and ask-close: acts only once on release, repeats never leak.
    let asked = caller.ask(&[], &login());
    window.shows("ask-fold");
    focus_id(&mut window, "ask-fold");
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
    assert!(
        window.has("ask-panel"),
        "Space on ask-fold must not fold before release"
    );
    release_key(&mut window, Key::Space);
    window.shows("ask-open");
    window.until("terminal focus after Space fold", |w| {
        w.focused().as_deref() == Some(term_id.as_str())
    });

    window.press("ask-open");
    window.shows("ask-close");
    focus_id(&mut window, "ask-close");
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
    assert!(
        window.has("ask-panel"),
        "Space on ask-close must not open confirmation before release"
    );
    release_key(&mut window, Key::Space);
    window.shows("ask-stop-bar");
    assert_eq!(window.focused().as_deref(), Some("ask-stop-keep"));
    focus_id(&mut window, "ask-stop-confirm");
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
    assert!(
        window.has("ask-stop-bar"),
        "Space on ask-stop-confirm must not stop before release"
    );
    release_key(&mut window, Key::Space);
    assert_eq!(
        window.answer_of(asked),
        json!({"result": "not_answered", "reason": "stopped", "next": STOPPED_NEXT})
    );
    window.until("terminal focus after Space close", |w| {
        w.focused().as_deref() == Some(term_id.as_str())
    });
    stroke_key(
        &mut window,
        Key::Space,
        Some(" "),
        Modifiers::default(),
        false,
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    wait_line(&mut window, &caller, "LINE-3:[ ]");

    // 4. Held Space repeats right after submitting ask-send with Space must not leak spaces.
    let asked = caller.ask(&[], &login());
    window.shows("ask-panel");
    window.press("ask-option-0");
    assert_eq!(window.focused().as_deref(), Some("ask-send"));
    let_pass(&mut window, Duration::from_millis(250));
    stroke_key(
        &mut window,
        Key::Space,
        Some(" "),
        Modifiers::default(),
        false,
    );
    window.answer_of(asked);
    window.gone("ask-panel");
    window.until("terminal focus after Space submit", |w| {
        w.focused().as_deref() == Some(term_id.as_str())
    });
    for _ in 0..3 {
        stroke_key(
            &mut window,
            Key::Space,
            Some(" "),
            Modifiers::default(),
            true,
        );
    }
    release_key(&mut window, Key::Space);
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    wait_line(&mut window, &caller, "LINE-4:[]");

    // Normal terminal Space + Enter still works afterward.
    stroke_key(
        &mut window,
        Key::Space,
        Some(" "),
        Modifiers::default(),
        false,
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    wait_line(&mut window, &caller, "LINE-5:[ ]");
}

#[test]
fn tab_entry_from_outside_options_remembers_focused_option() {
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };

    // Wide (1200x800): tabs are inline in header before ask-close -> ask-option-0.
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    // Shift+Tab from ask-own on Q1 (no Back button) -> ask-option-2 -> remembered after tab switch.
    focus_id(&mut window, "ask-own");
    stroke_key(&mut window, Key::Tab, None, shift, false);
    assert_eq!(window.focused().as_deref(), Some("ask-option-2"));
    window.press("ask-tab-1");
    window.press("ask-tab-0");
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-2"),
        "Shift+Tab from ask-own to last option must be remembered"
    );

    // Tab from ask-close walks through the second-row question tabs (320px Inspector)
    // into ask-option-0, which is remembered after tab switch (replaces 2).
    focus_id(&mut window, "ask-close");
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-tab-0"));
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-tab-1"));
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-tab-2"));
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-option-0"));
    window.press("ask-tab-1");
    window.press("ask-tab-0");
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-0"),
        "Tab from ask-close into option 0 must be remembered"
    );

    // On Q2 (has Back): ask-own sits above the button row, so Shift+Tab from
    // ask-own returns directly to ask-option-2 and Tab from ask-own moves to ask-back.
    window.press("ask-tab-1");
    window.shows("ask-back");
    focus_id(&mut window, "ask-own");
    stroke_key(&mut window, Key::Tab, None, shift, false);
    assert_eq!(window.focused().as_deref(), Some("ask-option-2"));
    focus_id(&mut window, "ask-own");
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-back"));
    window.press("ask-tab-0");
    window.press("ask-tab-1");
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-2"),
        "Shift+Tab from ask-back into last option must be remembered"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // Narrow (900x600): tabs sit in second row before ask-option-0.
    window.harness.resize(900., 600.);
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");
    // Move remembered focus to option 2 first, then Tab from ask-tab-2 into ask-option-0.
    focus_id(&mut window, "ask-own");
    stroke_key(&mut window, Key::Tab, None, shift, false);
    assert_eq!(window.focused().as_deref(), Some("ask-option-2"));
    focus_id(&mut window, "ask-tab-2");
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-option-0"));
    window.press("ask-tab-1");
    window.press("ask-tab-0");
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-0"),
        "Tab from narrow ask-tab-2 into option 0 must be remembered"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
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

fn focus_id(window: &mut Window, id: &str) {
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

fn press_and_release_space(window: &mut Window) {
    stroke_key(window, Key::Space, Some(" "), Modifiers::default(), false);
    release_key(window, Key::Space);
}

#[test]
fn single_question_click_focuses_answer_and_allows_repick() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    window.press("ask-option-0");
    assert!(
        window.has("ask-panel"),
        "clicking must not send immediately"
    );
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-send"),
        "single-question single-choice click must focus Answer"
    );

    // User can still change the choice before pressing Answer.
    window.press("ask-option-1");
    assert!(window.has("ask-panel"), "re-pick must not send immediately");
    assert_eq!(window.focused().as_deref(), Some("ask-send"));

    window.press("ask-send");
    let answer = window.answer_of(asked);
    assert_eq!(answer["answers"][0]["chosen"], json!(["Email"]));
}

fn advance_clock(clock: &Arc<Mutex<Instant>>, by: Duration) {
    *clock.lock().unwrap() += by;
}

#[test]
fn native_space_and_enter_respect_confirmation_guards_and_act_once() {
    let clock = Arc::new(Mutex::new(Instant::now()));
    let mut window = Window::open_with_clock(Arc::clone(&clock));
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.shows("inspector-waiting-dot");
    window.key(Key::Character("j".into()), command_j());
    window.shows("ask-panel");
    // Advance past the 220ms entry guard armed by ⌘J before testing Enter confirmation guard.
    advance_clock(&clock, Duration::from_millis(220));

    // Single-question confirmation (Answer): Enter picks option 0 and focuses ask-send.
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert!(window.has("ask-panel"));
    assert_eq!(window.focused().as_deref(), Some("ask-send"));

    // At 0ms (even after a 300ms real-time pause) and at 219ms: plain Enter,
    // repeat Enter, and native Space down+repeat+up must NOT send.
    std::thread::sleep(Duration::from_millis(300));
    for elapsed in [0u64, 219] {
        if elapsed > 0 {
            advance_clock(&clock, Duration::from_millis(elapsed));
        }
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
        stroke_key(
            &mut window,
            Key::Space,
            Some(" "),
            Modifiers::default(),
            false,
        );
        stroke_key(
            &mut window,
            Key::Space,
            Some(" "),
            Modifiers::default(),
            true,
        );
        release_key(&mut window, Key::Space);
        assert!(
            window.has("ask-panel"),
            "plain Enter, repeat Enter, and native Space must not bypass single-question guard (at {elapsed}ms)"
        );
    }

    // At 220ms: held Enter repeat STILL must not send.
    advance_clock(&clock, Duration::from_millis(1));
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    assert!(
        window.has("ask-panel"),
        "held Enter repeat must not submit after guard expires"
    );

    // After guard expires at 220ms, native Space press + release submits once.
    press_and_release_space(&mut window);
    let answer = window.answer_of(asked);
    assert_eq!(answer["answers"][0]["chosen"], json!(["Google"]));

    // Multi-question: native Space on single-choice Q1 advances once to Q2 (not Q3).
    let asked = caller.ask(&[], &three_questions());
    window.until("native space Q1", |w| {
        w.has("ask-panel") && w.texts().contains("Which tabs need notifications?")
    });
    window.key(Key::Character("j".into()), command_j());
    // Advance past the 220ms entry guard armed by ⌘J before pressing Space on Q1.
    advance_clock(&clock, Duration::from_millis(220));
    press_and_release_space(&mut window);
    assert!(
        window.texts().contains("When should notifications fire?"),
        "native Space on Q1 must advance once to Q2: {}",
        window.texts()
    );

    // Complete Q2 and Q3 to enter Review, then test immediate guards on Review.
    window.press("ask-option-0");
    window.press("ask-send");
    window.press("ask-option-0");
    window.shows("ask-row-2");
    assert_eq!(window.focused().as_deref(), Some("ask-send"));

    // At 0ms (even after a 300ms real-time pause) and at 219ms of entering Review:
    // plain Enter, repeat Enter, and native Space must NOT send.
    std::thread::sleep(Duration::from_millis(300));
    for elapsed in [0u64, 219] {
        if elapsed > 0 {
            advance_clock(&clock, Duration::from_millis(elapsed));
        }
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
        stroke_key(
            &mut window,
            Key::Space,
            Some(" "),
            Modifiers::default(),
            false,
        );
        stroke_key(
            &mut window,
            Key::Space,
            Some(" "),
            Modifiers::default(),
            true,
        );
        release_key(&mut window, Key::Space);
        assert!(
            window.has("ask-panel"),
            "plain Enter, repeat Enter, and native Space must not bypass Review guard (at {elapsed}ms)"
        );
    }

    // At 220ms: native Space press + release submits once.
    advance_clock(&clock, Duration::from_millis(1));
    press_and_release_space(&mut window);
    let answer = window.answer_of(asked);
    assert_eq!(answer["result"], "answered");
}

#[test]
fn review_top_tabs_edit_with_backup_cancel_lock_and_return_guard() {
    let clock = Arc::new(Mutex::new(Instant::now()));
    let mut window = Window::open_with_clock(Arc::clone(&clock));
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    window.press("ask-option-0");
    window.press("ask-option-0");
    write_own(&mut window, "Keep this note");
    window.press("ask-send");
    window.press("ask-option-0");
    window.shows("ask-row-2");

    // Click top tab ask-tab-1 from Review -> enters edit mode with backup and lock.
    window.press("ask-tab-1");
    window.shows("ask-cancel");
    assert!(window.texts().contains("When should notifications fire?"));

    // Top tabs and ArrowLeft/ArrowRight must stay locked during edit mode.
    window.key(Key::ArrowLeft, Modifiers::default());
    assert!(window.texts().contains("When should notifications fire?"));
    let _ = window.harness.runtime_mut().activate("ask-tab-0");
    window.harness.draw();
    assert!(window.texts().contains("When should notifications fire?"));

    // Modify picks and own answer, then Cancel -> restores both and arms return guard.
    window.press("ask-option-0"); // uncheck Waiting
    window.press("ask-option-2"); // check Failed
    write_own(&mut window, "Temporary change");
    window.press("ask-cancel");
    window.shows("ask-row-2");
    assert!(
        window.texts().contains("Waiting, Keep this note"),
        "Cancel from tab-edit must restore picks and own answer: {}",
        window.texts()
    );

    // Returning to Review via Cancel must arm Enter/Space guard through 219ms.
    std::thread::sleep(Duration::from_millis(300));
    for elapsed in [0u64, 219] {
        if elapsed > 0 {
            advance_clock(&clock, Duration::from_millis(elapsed));
        }
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
        press_and_release_space(&mut window);
        assert!(
            window.has("ask-panel"),
            "Returning to Review via Cancel must guard against immediate Enter/Space (at {elapsed}ms)"
        );
    }

    // Verify own answer is truly cleared (not written as empty) when single-choice option is picked.
    window.press("ask-tab-0");
    window.shows("ask-cancel");
    write_own(&mut window, "Draft custom");
    window.press("ask-option-1");
    window.shows("ask-row-2");
    // Returning to Review via update must also guard against immediate Enter/Space through 219ms.
    std::thread::sleep(Duration::from_millis(300));
    for elapsed in [0u64, 219] {
        if elapsed > 0 {
            advance_clock(&clock, Duration::from_millis(elapsed));
        }
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
        press_and_release_space(&mut window);
        assert!(
            window.has("ask-panel"),
            "Returning to Review via update must guard against immediate Enter/Space (at {elapsed}ms)"
        );
    }

    // Re-open Q1 and confirm the own-answer field is actually empty.
    window.press("ask-tab-0");
    window.shows("ask-own");
    window.harness.runtime_mut().activate("ask-own").unwrap();
    window.harness.draw();
    let snap = window
        .harness
        .runtime()
        .input_snapshot()
        .expect("ask-own snapshot");
    assert_eq!(snap.value, "", "own-answer field must be genuinely empty");
    window.press("ask-cancel");
    window.shows("ask-row-2");

    // Re-open Q1 and return via update so the 220ms boundary verifies the
    // update guard itself (opening Q1 cleared the earlier update guard, and
    // Cancel above armed a separate Cancel guard).
    window.press("ask-tab-0");
    window.shows("ask-cancel");
    window.press("ask-option-1");
    window.shows("ask-row-2");
    for elapsed in [0u64, 219] {
        if elapsed > 0 {
            advance_clock(&clock, Duration::from_millis(elapsed));
        }
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
        press_and_release_space(&mut window);
        assert!(
            window.has("ask-panel"),
            "Returning to Review via update must guard against immediate Enter/Space (at {elapsed}ms)"
        );
    }

    advance_clock(&clock, Duration::from_millis(1));
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    let answer = window.answer_of(asked);
    assert_eq!(
        answer["answers"][0],
        json!({"name": "Scope", "chosen": ["All"], "own": null})
    );
    assert_eq!(
        answer["answers"][1],
        json!({"name": "Timing", "chosen": ["Waiting"], "own": "Keep this note"})
    );

    // Separate question: verify the Cancel-to-Review guard itself blocks
    // Enter/Space at 0ms and 219ms and submits once at 220ms.
    let asked_cancel = caller.ask(&[], &three_questions());
    window.until("cancel guard Q1", |w| {
        w.has("ask-panel") && w.texts().contains("Which tabs need notifications?")
    });
    window.press("ask-option-0");
    window.press("ask-option-0");
    window.press("ask-send");
    window.press("ask-option-0");
    window.shows("ask-row-2");
    window.press("ask-tab-0");
    window.shows("ask-cancel");
    window.press("ask-cancel");
    window.shows("ask-row-2");
    for elapsed in [0u64, 219] {
        if elapsed > 0 {
            advance_clock(&clock, Duration::from_millis(elapsed));
        }
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
        press_and_release_space(&mut window);
        assert!(
            window.has("ask-panel"),
            "Returning to Review via Cancel must guard against immediate Enter/Space (at {elapsed}ms)"
        );
    }
    advance_clock(&clock, Duration::from_millis(1));
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    let cancel_answer = window.answer_of(asked_cancel);
    assert_eq!(
        cancel_answer["answers"][0],
        json!({"name": "Scope", "chosen": ["Background"], "own": null})
    );
}

#[test]
fn non_input_controls_support_arrows_and_digits_while_own_field_keeps_arrows_and_ime() {
    use surface_app::{Event, ImeEvent, KeyOutcome};

    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    // Non-input controls: ask-tab-0 supports ArrowRight/Left and digits.
    focus_id(&mut window, "ask-tab-0");
    stroke_key(
        &mut window,
        Key::Character("2".into()),
        Some("2"),
        Modifiers::default(),
        false,
    );
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    focus_id(&mut window, "ask-tab-0");
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(
        window.texts().contains("When should notifications fire?"),
        "ArrowRight from ask-tab-0 must switch to Q2"
    );

    // On Q2 (multi-choice), ask-back supports digits (toggle+focus) and ArrowLeft/ArrowRight.
    focus_id(&mut window, "ask-back");
    stroke_key(
        &mut window,
        Key::Character("2".into()),
        Some("2"),
        Modifiers::default(),
        false,
    );
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    assert!(window.texts().contains("1 chosen"));

    focus_id(&mut window, "ask-back");
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(
        window.texts().contains("How much detail to show?"),
        "ArrowRight from ask-back must switch to Q3"
    );

    // From Q3 back to Q2, ask-send (Next) supports ArrowLeft/Right and digits.
    stroke_key(
        &mut window,
        Key::ArrowLeft,
        None,
        Modifiers::default(),
        false,
    );
    assert!(window.texts().contains("When should notifications fire?"));
    focus_id(&mut window, "ask-send");
    stroke_key(
        &mut window,
        Key::Character("3".into()),
        Some("3"),
        Modifiers::default(),
        false,
    );
    assert!(
        window.texts().contains("2 chosen"),
        "Digit from ask-send on multi-choice must toggle option 3"
    );
    focus_id(&mut window, "ask-send");
    stroke_key(
        &mut window,
        Key::ArrowLeft,
        None,
        Modifiers::default(),
        false,
    );
    assert!(
        window.texts().contains("Which tabs need notifications?"),
        "ArrowLeft from ask-send must switch to Q1"
    );

    // Own-answer field: all 4 arrow keys stay with text cursor; ArrowLeft moves caret inside text.
    write_own(&mut window, "ab");
    stroke_key(
        &mut window,
        Key::ArrowLeft,
        None,
        Modifiers::default(),
        false,
    );
    types(&mut window, "X");
    let val = window
        .harness
        .runtime()
        .input_snapshot()
        .expect("own input")
        .value;
    assert_eq!(val, "aXb", "ArrowLeft inside ask-own must move text cursor");
    for arrow in [
        Key::ArrowRight,
        Key::ArrowUp,
        Key::ArrowDown,
        Key::ArrowLeft,
    ] {
        stroke_key(&mut window, arrow, None, Modifiers::default(), false);
        assert_eq!(
            window.focused().as_deref(),
            Some("ask-own"),
            "all arrows inside ask-own must keep focus in the text field"
        );
    }

    // Complete answers to reach Review, test ask-back ArrowLeft/ArrowRight on Review and digits ignored on Review.
    window.press("ask-option-0");
    window.press("ask-send"); // Q2 already has 2 chosen -> Q3
    window.press("ask-option-0"); // Q3 -> Review
    window.shows("ask-row-2");
    focus_id(&mut window, "ask-back");
    stroke_key(
        &mut window,
        Key::Character("1".into()),
        Some("1"),
        Modifiers::default(),
        false,
    );
    assert!(window.has("ask-row-2"), "digits must do nothing on Review");
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(
        window.has("ask-row-2"),
        "ArrowRight on Review must stay on Review"
    );
    stroke_key(
        &mut window,
        Key::ArrowLeft,
        None,
        Modifiers::default(),
        false,
    );
    assert!(
        window.texts().contains("How much detail to show?"),
        "ArrowLeft from ask-back on Review must return to Q3"
    );

    // Edit Q1 from Review -> ask-cancel supports digits and locks ArrowLeft/ArrowRight.
    window.press("ask-option-0");
    window.shows("ask-row-2");
    window.press("ask-row-0");
    window.shows("ask-cancel");
    focus_id(&mut window, "ask-cancel");
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(
        window.texts().contains("Which tabs need notifications?"),
        "ArrowRight from ask-cancel must stay locked during edit"
    );
    stroke_key(
        &mut window,
        Key::Character("2".into()),
        Some("2"),
        Modifiers::default(),
        false,
    );
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-1"),
        "Digit from ask-cancel must focus option 2"
    );
    window.press("ask-cancel");
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // Single-choice question with option already picked + empty own-answer field:
    // Enter in empty ask-own must NOT send or advance with the old option!
    let asked = caller.ask(&[], &login());
    window.shows("ask-panel");
    window.press("ask-option-0");
    window.harness.runtime_mut().activate("ask-own").unwrap();
    window.harness.draw();
    let snap = window
        .harness
        .runtime()
        .input_snapshot()
        .expect("ask-own snapshot");
    assert_eq!(snap.value, "");
    let_pass(&mut window, Duration::from_millis(250));
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert!(
        window.has("ask-panel"),
        "Enter in empty ask-own on single-question must not submit old picked option"
    );

    // IME Preedit owns Enter; Commit keeps text without sending.
    window
        .harness
        .runtime_mut()
        .dispatch(Event::Ime(ImeEvent::Preedit {
            text: "ㄇㄚ".to_owned(),
            selection: None,
        }))
        .expect("ime preedit");
    window.harness.draw();
    let outcome = stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert!(
        matches!(outcome, KeyOutcome::Composing),
        "IME Preedit must own Enter: {outcome:?}"
    );
    assert!(window.has("ask-panel"));
    window
        .harness
        .runtime_mut()
        .dispatch(Event::Ime(ImeEvent::Commit("用郵件".to_owned())))
        .expect("ime commit");
    window.harness.draw();
    assert!(window.has("ask-panel"), "IME Commit must not advance/send");
    assert_eq!(
        window
            .harness
            .runtime()
            .input_snapshot()
            .expect("own snapshot")
            .value,
        "用郵件"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");

    // Multi-question single-choice with option picked + empty own field -> Enter must not advance!
    let asked = caller.ask(&[], &three_questions());
    window.until("empty own multi", |w| {
        w.has("ask-panel") && w.texts().contains("Which tabs need notifications?")
    });
    window.press("ask-option-0"); // Q1 -> Q2
    window.key(Key::ArrowLeft, Modifiers::default()); // back to Q1 (option 0 picked, own empty)
    window.harness.runtime_mut().activate("ask-own").unwrap();
    window.harness.draw();
    assert_eq!(
        window
            .harness
            .runtime()
            .input_snapshot()
            .expect("own snapshot")
            .value,
        ""
    );
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert!(
        window.texts().contains("Which tabs need notifications?"),
        "Enter in empty ask-own on multi-question single-choice must not advance with old pick"
    );
    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

#[test]
fn tab_option_focus_is_remembered_across_question_switches() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &three_questions());
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-panel");

    window.key(Key::Character("j".into()), command_j());
    assert_eq!(window.focused().as_deref(), Some("ask-option-0"));

    // Tab to option 1, ArrowRight -> Q2, ArrowLeft -> Q1: must remember option 1.
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    assert!(window.texts().contains("When should notifications fire?"));
    stroke_key(
        &mut window,
        Key::ArrowLeft,
        None,
        Modifiers::default(),
        false,
    );
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-1"),
        "Tab focus on option 1 must survive ArrowRight/ArrowLeft"
    );

    // Tab to option 2, click ask-tab-1 -> Q2, click ask-tab-0 -> Q1: must remember option 2.
    stroke_key(&mut window, Key::Tab, None, Modifiers::default(), false);
    assert_eq!(window.focused().as_deref(), Some("ask-option-2"));
    window.press("ask-tab-1");
    window.press("ask-tab-0");
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-2"),
        "Tab focus on option 2 must survive top-tab switch"
    );

    // Also verify direct Event::FocusNext (platform Tab without Key::Tab on_key).
    focus_id(&mut window, "ask-option-0");
    window
        .harness
        .runtime_mut()
        .dispatch(surface_app::Event::FocusNext { reverse: false })
        .expect("FocusNext");
    window.harness.draw();
    assert_eq!(window.focused().as_deref(), Some("ask-option-1"));
    stroke_key(
        &mut window,
        Key::ArrowRight,
        None,
        Modifiers::default(),
        false,
    );
    stroke_key(
        &mut window,
        Key::ArrowLeft,
        None,
        Modifiers::default(),
        false,
    );
    assert_eq!(
        window.focused().as_deref(),
        Some("ask-option-1"),
        "Event::FocusNext focus on option 1 must survive ArrowRight/ArrowLeft"
    );

    window.press("ask-close");
    window.press("ask-stop-confirm");
    window.answer_of(asked);
    window.gone("ask-panel");
}

const ASKED_BACK_NEXT: &str =
    "The user has not decided yet. Answer this in a few sentences, then ask again with the same tool. This is no answer and no approval.";
const STOPPED_NEXT: &str =
    "The user closed the question and wants you to stop. Do not decide by yourself, do not go on with other work, do not ask the question again (not even in plain text), and do not list or offer the options again. Reply with one short sentence saying you stopped and are waiting for the next message, then end your turn.";

fn value_of(window: &Window, id: &str) -> String {
    let dom = window.harness.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no node {id}"));
    dom.get(node)
        .expect("node data")
        .text_value()
        .unwrap_or_default()
        .to_owned()
}

fn is_disabled(window: &Window, id: &str) -> bool {
    let dom = window.harness.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no node {id}"));
    dom.get(node).expect("node data").is_disabled()
}

fn set_text(window: &mut Window, id: &str, text: &str) {
    window.press(id);
    let cmd_a = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    stroke_key(window, Key::Character("a".into()), Some("a"), cmd_a, false);
    window
        .harness
        .runtime_mut()
        .dispatch(surface_app::Event::Text(text.into()))
        .expect("set text");
    window.harness.draw();
}

#[test]
fn ask_the_agent_first_sends_exact_result_once_and_keeps_drafts_apart() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.open_questions();
    window.shows("ask-panel");
    window.shows("ask-first");

    // Pick option 0 and keep an own answer draft first.
    window.press("ask-option-0");
    set_text(&mut window, "ask-own", "my own draft");
    assert_eq!(value_of(&window, "ask-own"), "my own draft");

    // Open Ask the agent first.
    window.press("ask-first");
    window.shows("ask-back-input");
    window.shows("ask-back-cancel");
    window.shows("ask-back-send");
    assert!(window
        .texts()
        .contains("What do you want to know? The agent explains and asks again."));
    assert!(window.texts().contains("Back to the choices"));
    assert!(window
        .texts()
        .contains("Enter Ask · Esc Back to the choices"));

    // Blank-only text cannot be sent.
    set_text(&mut window, "ask-back-input", "   ");
    assert!(is_disabled(&window, "ask-back-send"));
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert!(window.has("ask-panel"));

    // Type a question back, go back with Esc, verify both drafts survive.
    set_text(
        &mut window,
        "ask-back-input",
        "What do you mean by compact?",
    );
    stroke_key(&mut window, Key::Escape, None, Modifiers::default(), false);
    window.gone("ask-back-input");
    assert_eq!(value_of(&window, "ask-own"), "my own draft");

    // Reopen Ask the agent first: text is still there.
    window.press("ask-first");
    assert_eq!(
        value_of(&window, "ask-back-input"),
        "What do you mean by compact?"
    );

    // Send with Enter and verify exact JSON (no "name" field for 1 question).
    focus_id(&mut window, "ask-back-input");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    assert_eq!(
        window.answer_of(asked),
        json!({
            "result": "asked_back",
            "message": "What do you mean by compact?",
            "next": ASKED_BACK_NEXT
        })
    );
    // Wait for `ask.sent` to remove the pending panel, then unfold Questions (#539 Rule 5).
    window.gone("ask-panel");
    window.open_questions();
    window.until("outcome", |w| {
        w.texts()
            .contains("Your question went to the agent. It explains and asks again.")
    });
    assert!(!window.has("ask-answered"));
    assert!(!window.texts().contains("Answered:"));
}

#[test]
fn ask_the_agent_first_on_three_questions_includes_name_and_hides_on_review() {
    let mut window = Window::open();
    let caller = window.caller();
    let req = json!({"questions": [
        {"name": "First", "question": "Q1?", "options": [{"label": "A"}, {"label": "B"}]},
        {"name": "Second", "question": "Q2?", "options": [{"label": "C"}, {"label": "D"}]},
        {"name": "Third", "question": "Q3?", "options": [{"label": "E"}, {"label": "F"}]}
    ]});
    let asked = caller.ask(&[], &req);
    window.open_questions();
    window.shows("ask-first");

    // Save an ask-back draft on Q1, go back, pick A and move to Q2.
    window.press("ask-first");
    set_text(&mut window, "ask-back-input", "about first");
    window.press("ask-back-cancel");
    window.press("ask-option-0");
    window.until("q2", |w| w.texts().contains("Q2?"));

    // Save a different ask-back draft on Q2, go back, pick D and Q3 option E -> review.
    window.press("ask-first");
    set_text(&mut window, "ask-back-input", "about second");
    window.press("ask-back-cancel");
    window.press("ask-option-1");
    window.until("q3", |w| w.texts().contains("Q3?"));
    window.press("ask-option-0");
    window.shows("ask-row-0");
    // Rule 9: not on the review list.
    assert!(!window.has("ask-first"));

    // Edit Q2 from review, fold & reopen, verify Q2's ask-back draft is still there.
    window.press("ask-row-1");
    window.press("ask-fold");
    window.press("ask-open");
    window.press("ask-first");
    assert_eq!(value_of(&window, "ask-back-input"), "about second");

    window.press("ask-back-send");
    assert_eq!(
        window.answer_of(asked),
        json!({
            "result": "asked_back",
            "name": "Second",
            "message": "about second",
            "next": ASKED_BACK_NEXT
        })
    );
}

#[test]
fn close_confirms_first_blocks_keys_behind_and_sends_stopped_once() {
    let mut window = Window::open();
    let caller = window.caller();
    let asked = caller.ask(&[], &login());
    window.open_questions();
    window.shows("ask-close");

    // Open ask-first, type text, then press ✕: mutually exclusive.
    window.press("ask-first");
    set_text(&mut window, "ask-back-input", "keep this question");
    window.press("ask-close");
    window.gone("ask-back-input");
    window.shows("ask-stop-bar");
    window.shows("ask-stop-keep");
    window.shows("ask-stop-confirm");
    assert!(window.texts().contains("Tell the agent to stop?"));
    assert!(window
        .texts()
        .contains("It ends its turn and waits for you. It does not choose by itself."));
    assert!(window.texts().contains("Keep the question"));
    assert!(window.texts().contains("Tell it to stop"));

    // Focus lands on Keep the question; stray Enter keeps it and restores ask-back-input + focus.
    assert_eq!(window.focused().as_deref(), Some("ask-stop-keep"));
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    window.gone("ask-stop-bar");
    window.shows("ask-back-input");
    assert_eq!(value_of(&window, "ask-back-input"), "keep this question");
    assert_eq!(window.focused().as_deref(), Some("ask-back-input"));
    window.press("ask-back-cancel");

    // Open confirmation from choices; number keys, arrows, and Esc do not reach choices,
    // and Esc restores focus to ask-close.
    window.press("ask-close");
    window.shows("ask-stop-bar");
    stroke_key(
        &mut window,
        Key::Character("1".into()),
        Some("1"),
        Modifiers::default(),
        false,
    );
    stroke_key(
        &mut window,
        Key::ArrowDown,
        None,
        Modifiers::default(),
        false,
    );
    assert!(window.has("ask-stop-bar"));
    stroke_key(&mut window, Key::Escape, None, Modifiers::default(), false);
    window.gone("ask-stop-bar");
    assert!(window.has("ask-panel"));
    assert_eq!(window.focused().as_deref(), Some("ask-close"));

    // Confirm stop once.
    window.press("ask-close");
    window.shows("ask-stop-confirm");
    focus_id(&mut window, "ask-stop-confirm");
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), true);
    assert_eq!(
        window.answer_of(asked),
        json!({
            "result": "not_answered",
            "reason": "stopped",
            "next": STOPPED_NEXT
        })
    );
    // Wait for `ask.sent` to remove the pending panel, then unfold Questions (#539 Rule 5).
    window.gone("ask-panel");
    window.open_questions();
    window.until("stopped outcome", |w| {
        w.texts()
            .contains("The agent was told to stop and wait for you.")
    });
    assert!(!window.has("ask-answered"));
    assert!(!window.texts().contains("Answered:"));
}

#[test]
fn caller_gone_while_asking_back_or_confirming_stop_shows_left_notice() {
    // Case 1: caller disappears while ask-first is open.
    {
        let mut window = Window::open();
        let caller = window.caller();
        let mut asked = caller.ask(&[], &login());
        window.open_questions();
        window.press("ask-first");
        set_text(&mut window, "ask-back-input", "why?");
        let _ = asked.kill();
        let _ = asked.wait();
        window.until("notice", |w| {
            w.texts()
                .contains("The agent no longer waits for an answer")
        });
        assert!(!window
            .texts()
            .contains("Your question went to the agent. It explains and asks again."));
        assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    }
    // Case 2: caller disappears while stop confirmation is open.
    {
        let mut window = Window::open();
        let caller = window.caller();
        let mut asked = caller.ask(&[], &login());
        window.open_questions();
        window.press("ask-close");
        window.shows("ask-stop-bar");
        let _ = asked.kill();
        let _ = asked.wait();
        window.until("notice", |w| {
            w.texts()
                .contains("The agent no longer waits for an answer")
        });
        assert!(!window
            .texts()
            .contains("The agent was told to stop and wait for you."));
        assert_eq!(window.focused().as_deref(), Some("ask-notice"));
    }
}

#[test]
fn cmd_j_back_to_ask_back_input_guards_stray_enter_for_220ms() {
    let clock = Arc::new(Mutex::new(Instant::now()));
    let mut window = Window::open_with_clock(Arc::clone(&clock));
    let caller = window.caller();
    let mut asked = caller.ask(&[], &login());
    window.open_questions();
    window.press("ask-first");
    set_text(&mut window, "ask-back-input", "unfinished question");

    // Leave panel focus to terminal while keeping ask-back-input open.
    let term_id = format!("terminal-input-{}", caller.session);
    focus_id(&mut window, &term_id);
    assert_eq!(window.focused().as_deref(), Some(term_id.as_str()));

    // Cmd+J returns focus to ask-back-input and arms the 220 ms Enter guard.
    window.key(Key::Character("j".into()), command_j());
    assert_eq!(window.focused().as_deref(), Some("ask-back-input"));

    // At 0ms (even after a 300ms real-time pause) and at 219ms: stray Enter
    // must NOT send unfinished text.
    std::thread::sleep(Duration::from_millis(300));
    for elapsed in [0u64, 219] {
        if elapsed > 0 {
            advance_clock(&clock, Duration::from_millis(elapsed));
        }
        stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
        window.harness.draw();
        // Sending immediately sets `pending_send` and renders the panel with
        // `without_interaction(None)` before the socket write or child exit finishes.
        window
            .harness
            .runtime_mut()
            .activate("ask-back-input")
            .unwrap_or_else(|err| {
                panic!(
                    "stray Enter right after Cmd+J must leave ask-back-input interactive (at {elapsed}ms): {err:?}"
                )
            });
        assert!(
            window.has("ask-back-input"),
            "stray Enter right after Cmd+J must not send unfinished ask-back text (at {elapsed}ms)"
        );
        assert!(
            asked.try_wait().unwrap().is_none(),
            "ask caller must still wait at {elapsed}ms"
        );
        assert_eq!(value_of(&window, "ask-back-input"), "unfinished question");
    }

    // At 220ms: Enter sends the text once.
    advance_clock(&clock, Duration::from_millis(1));
    stroke_key(&mut window, Key::Enter, None, Modifiers::default(), false);
    assert_eq!(
        window.answer_of(asked),
        json!({
            "result": "asked_back",
            "message": "unfinished question",
            "next": ASKED_BACK_NEXT
        })
    );
}

#[test]
fn mcp_and_hook_end_to_end_receive_asked_back_and_stopped() {
    let mut window = Window::open();
    let caller = window.caller();

    // 1. MCP asked_back
    let mut server = Mcp::start(&caller, &[]);
    server.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}));
    let _ = server.next(&mut window);
    server.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rusterm_ask_user","arguments":login()}}));
    window.shows("inspector-waiting-dot");
    window.open_questions();
    window.shows("ask-first");
    window.press("ask-first");
    set_text(&mut window, "ask-back-input", "Which option is safer?");
    window.press("ask-back-send");
    let reply = server.next(&mut window);
    assert_eq!(reply["result"]["isError"], json!(false));
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "result": "asked_back",
            "message": "Which option is safer?",
            "next": ASKED_BACK_NEXT
        })
    );

    // 2. MCP stopped
    server.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rusterm_ask_user","arguments":login()}}));
    window.open_questions();
    window.shows("ask-close");
    window.press("ask-close");
    window.press("ask-stop-confirm");
    let reply = server.next(&mut window);
    assert_eq!(reply["result"]["isError"], json!(false));
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "result": "not_answered",
            "reason": "stopped",
            "next": STOPPED_NEXT
        })
    );
    server.close();
    let _ = server.child.wait();

    // 3. Claude hook asked_back
    let hook_in = json!({"tool_name": "AskUserQuestion", "tool_input": tea()}).to_string();
    let h1 = caller.hook(&[], &hook_in);
    window.shows("ask-first");
    window.press("ask-first");
    set_text(&mut window, "ask-back-input", "What tea?");
    window.press("ask-back-send");
    let (code, out, _) = window.end_of(h1);
    assert_eq!(code, 0);
    let h1_json: Value = serde_json::from_str(&out).expect("hook json");
    assert_eq!(h1_json["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason: Value = serde_json::from_str(
        h1_json["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        reason,
        json!({
            "result": "asked_back",
            "message": "What tea?",
            "next": ASKED_BACK_NEXT
        })
    );

    // 4. Claude hook stopped
    let h2 = caller.hook(&[], &hook_in);
    window.shows("ask-close");
    window.press("ask-close");
    window.press("ask-stop-confirm");
    let (code, out, _) = window.end_of(h2);
    assert_eq!(code, 0);
    let h2_json: Value = serde_json::from_str(&out).expect("hook json");
    assert_eq!(h2_json["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason: Value = serde_json::from_str(
        h2_json["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        reason,
        json!({
            "result": "not_answered",
            "reason": "stopped",
            "next": STOPPED_NEXT
        })
    );
}
