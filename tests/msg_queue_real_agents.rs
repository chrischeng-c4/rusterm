//! Real agents, by hand only: REAL_HOME, REAL_USER, REAL_PATH, REAL_DIR (a trusted folder),
//! `--ignored --test-threads=1`. Answers no question and uses no tools.
mod support;

use std::time::{Duration, Instant};

use rusterm::daemon::SpawnSessionRequest;
use serde_json::{json, Value};
use support::sh;
use support::slow_app::{App, ECHO};
use surface_platform::Clipboard;

const STORY: &str = "Write a story of about 700 words about a lighthouse. Use no tools. End with the single line STORY-END.";

fn status(app: &mut App) -> String {
    app.call("tab.status", json!({"session_id": 1}))["status"]
        .as_str()
        .unwrap_or("?")
        .to_owned()
}

fn screen(app: &App) -> String {
    app.direct.tail_lines(1, 400).expect("tail").join("\n")
}

/// Serves the window, notes each change of the state, and stops at `done`.
fn run(app: &mut App, t0: Instant, what: &str, limit: u64, done: impl Fn(&str, &str) -> bool) {
    let (end, mut last) = (Instant::now() + Duration::from_secs(limit), String::new());
    loop {
        app.serve(Duration::from_millis(150));
        let (now, text) = (status(app), screen(app));
        if now != last {
            eprintln!("{:6.1}s {what}: {now}", t0.elapsed().as_secs_f32());
            last.clone_from(&now);
        }
        if done(&now, &text) {
            return;
        }
        assert!(Instant::now() < end, "timeout {what} ({now}):\n{text}");
    }
}

fn say(app: &mut App, t0: Instant, text: &str) -> Value {
    let start = Instant::now();
    let sent = app.call(
        "msg.send",
        json!({"to": "1", "message": text, "from_label": "tester"}),
    );
    let one = sent["deliveries"][0].clone();
    eprintln!(
        "{:6.1}s sent in {:?}: {one}",
        t0.elapsed().as_secs_f32(),
        start.elapsed()
    );
    one
}

fn state_of(app: &mut App, id: &Value) -> String {
    let all = app.call("msg.history", json!({"session_id": 1}));
    let list = all["messages"]
        .as_array()
        .or(all.as_array())
        .cloned()
        .unwrap_or_default();
    list.iter()
        .find(|m| &m["id"] == id)
        .map_or("?".into(), |m| {
            m["status"].as_str().unwrap_or("?").to_owned()
        })
}

fn whole(tag: &str, command: &str) {
    let (home, dir) = (
        std::env::var("REAL_HOME").unwrap(),
        std::env::var("REAL_DIR").unwrap(),
    );
    let (path, user) = (
        std::env::var("REAL_PATH").unwrap(),
        std::env::var("REAL_USER").unwrap(),
    );
    let mut app = App::with(tag, Clipboard::memory(), |client| {
        let real = sh(&format!("cd '{dir}'; export HOME='{home}' USER='{user}' LOGNAME='{user}' PATH='{path}'; exec {command}"));
        for options in [sh(ECHO), real] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    let t0 = Instant::now();
    let rest = |now: &str| now == "idle" || now == "done";
    run(&mut app, t0, "start", 25, |now, _| rest(now));
    app.serve(Duration::from_secs(3));

    // 1. Idle: delivered at once.
    let first = say(&mut app, t0, STORY);
    assert_eq!(first["status"], "delivered", "{first}");
    run(&mut app, t0, "story starts", 15, |now, _| now == "running");

    // 2. Busy: two messages wait, and the sender hears it at once.
    let start = Instant::now();
    let a = say(
        &mut app,
        t0,
        "Reply with only this word in lower case: PAPAYA",
    );
    let b = say(
        &mut app,
        t0,
        "Reply with only this word in lower case: WALNUT",
    );
    assert_eq!(
        (&a["status"], &b["status"]),
        (&json!("queued"), &json!("queued"))
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );

    // 3. Nothing of them is seen before the turn has ended.
    run(&mut app, t0, "story", 90, |now, text| {
        assert!(
            now != "running" || !text.contains("PAPAYA"),
            "it was interrupted:\n{text}"
        );
        text.contains("PAPAYA") || rest(now)
    });
    // 4. One after the other, each once, in order.
    run(&mut app, t0, "answers", 90, |now, text| {
        rest(now) && text.contains("walnut")
    });
    app.serve(Duration::from_secs(4));
    let text = screen(&app);
    assert_eq!(text.matches("PAPAYA").count(), 1, "{text}");
    assert_eq!(text.matches("WALNUT").count(), 1, "{text}");
    let at = |word: &str| text.find(word).unwrap_or(usize::MAX);
    assert!(
        at("PAPAYA") < at("papaya") && at("papaya") < at("WALNUT") && at("WALNUT") < at("walnut"),
        "{text}"
    );
    assert_eq!(
        (state_of(&mut app, &a["id"]), state_of(&mut app, &b["id"])),
        ("delivered".into(), "delivered".into())
    );

    // 5. A draft of the user stays, and the message comes after it is gone.
    app.direct.write_user(1, b"my own draft").expect("type");
    app.serve(Duration::from_secs(1));
    let c = say(
        &mut app,
        t0,
        "Reply with only this word in lower case: CHERRY",
    );
    let text = screen(&app);
    assert!(text.contains("my own draft"), "{text}");
    if c["status"] == "queued" {
        assert!(!text.contains("CHERRY"), "{text}");
        app.direct.write_user(1, &[0x7f; 12]).expect("delete");
    } else {
        assert_eq!(c["status"], "delivered", "{c}"); // Claude can put a draft aside.
    }
    run(&mut app, t0, "after the draft", 60, |now, text| {
        rest(now) && text.contains("cherry")
    });
    assert_eq!(screen(&app).matches("CHERRY").count(), 1);
    eprintln!("{:6.1}s {tag}: all right", t0.elapsed().as_secs_f32());
}

#[test]
#[ignore = "starts the real Claude Code"]
fn claude() {
    whole("rclaude", "claude --model claude-haiku-5-5");
}

#[test]
#[ignore = "starts the real Codex"]
fn codex() {
    let effort = std::env::var("REAL_CODEX_EFFORT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "low".into());
    whole(
        "rcodex",
        &format!("codex --no-daemon -c model_reasoning_effort={effort}"),
    );
}

#[test]
#[ignore = "starts the real Antigravity CLI"]
fn agy() {
    whole(
        "ragy",
        "agy --no-server --model gemini-helium --effort medium",
    );
}
