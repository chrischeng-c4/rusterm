//! A message to a tab leaves the draft of the user alone (#238). The real
//! window, control socket and `rustermd`, with a stand-in for Claude Code.

mod support;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rusterm::daemon::SpawnSessionRequest;
use rusterm::terminal::SpawnOptions;
use serde_json::{json, Value};
use support::fake_agy::FakeAgy;
use support::fake_claude::FakeClaude;
use support::fake_codex::FakeCodex;
use support::home::Alone;
use support::slow_app::{empty_home, App, ECHO};
use support::slow_daemon::Cut;
use support::{sh, PATIENCE};
use surface_app::Event;
use surface_platform::Clipboard;

/// Runs in a tab: `FAKE` says how it starts.
#[test]
#[ignore = "the stand-in for Claude Code"]
fn stand_in() {
    let Ok(setup) = std::env::var("FAKE") else {
        return;
    };
    let (mut claude, mut lag, mut gate) = (FakeClaude::default(), 0, None);
    let (mut deaf, mut paste) = (false, true);
    // For a tab with a shell: it sets the terminal itself, and reports once.
    let (mut job, mut once) = (false, false);
    for part in setup.split(';').filter(|part| !part.is_empty()) {
        match part.split_once('=') {
            Some(("draft", text)) => claude.paste(text),
            Some(("stash", text)) => claude.stash = Some((text.into(), false)),
            _ if part == "question" => claude.question = true,
            Some(("lag", text)) => lag = text.parse().expect("ms"),
            Some(("gate", path)) => gate = Some(PathBuf::from(path)),
            _ if part == "working" => claude.working = true,
            _ if part == "inline" => claude.inline = true,
            _ if part == "deaf" => deaf = true,
            _ if part == "no-paste" => paste = false,
            _ if part == "job" => job = true,
            _ if part == "once" => once = true,
            _ => panic!("{part}"),
        }
    }
    if job {
        raw();
    }
    let mut reported = false;
    let mut late = Vec::new();
    let (send, keys) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 65536];
        if deaf {
            loop {
                std::thread::park();
            }
        }
        loop {
            match std::io::stdin().read(&mut bytes) {
                Ok(n @ 1..) => drop(send.send(bytes[..n].to_vec())),
                // As a read that a stop has broken off.
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                _ => return,
            }
        }
    });
    loop {
        // SAFETY: the call fills a plain struct that is ours.
        let size = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            libc::ioctl(0, libc::TIOCGWINSZ, &mut size);
            size
        };
        let size = (usize::from(size.ws_col), usize::from(size.ws_row));
        let mut out = std::io::stdout();
        if size != (claude.columns, claude.rows) || claude.columns > 0 {
            (claude.columns, claude.rows) = size;
            let mut screen = claude.screen();
            if once && std::mem::replace(&mut reported, true) {
                let from = screen.find("\x1b]7501;").expect("a report");
                let to = from + screen[from..].find('\x07').expect("its end");
                screen.replace_range(from..=to, "");
            }
            let _ = out.write_all(screen.as_bytes());
            if !paste {
                let _ = out.write_all(b"\x1b[?2004l");
            }
            let _ = out.flush();
        }
        match keys.recv_timeout(Duration::from_millis(100)) {
            // As Claude Code does it at Ctrl+Z: it stops itself, and draws
            // again when the shell lets it go on.
            Ok(bytes) if job && bytes == b"\x1a" => {
                // SAFETY: the process group of this stand-in, which the
                // shell of the test has made for it.
                unsafe { libc::kill(0, libc::SIGSTOP) };
                raw();
            }
            Ok(bytes) => {
                late.push(bytes);
                std::thread::sleep(Duration::from_millis(lag));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        // Until then it draws the box as it was, also in another size.
        if gate.as_ref().is_none_or(|gate| gate.exists()) {
            late.drain(..).for_each(|bytes| claude.key(&bytes));
        }
    }
}

/// As `stty raw -echo`.
fn raw() {
    // SAFETY: the calls fill and read a plain struct that is ours.
    unsafe {
        let mut tty: libc::termios = std::mem::zeroed();
        libc::tcgetattr(0, &mut tty);
        libc::cfmakeraw(&mut tty);
        libc::tcsetattr(0, libc::TCSANOW, &tty);
    }
}

fn claude(setup: &str) -> SpawnOptions {
    let me = std::env::current_exe().expect("this test");
    sh(&format!(
        "stty raw -echo; exec '{}' --exact stand_in --ignored --nocapture",
        me.display()
    ))
    .env("FAKE", setup)
}

/// A shell (tab 0) and one tab for each stand-in, from 1 on.
fn open(tag: &str, setups: &[&str]) -> App {
    empty_home();
    let app = App::with(tag, Clipboard::memory(), |client| {
        let all = std::iter::once(sh(ECHO)).chain(setups.iter().map(|s| claude(s)));
        for options in all {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    for id in 1..=setups.len() as u64 {
        until(&app, id, "Claude Code", |text| {
            text.contains("auto mode") || text.contains("proceed?")
        });
    }
    app
}

fn screen(app: &App, id: u64) -> String {
    app.direct.tail_lines(id, 100).expect("tail").join("\n")
}

fn until(app: &App, id: u64, what: &str, done: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done(&screen(app, id)) {
        assert!(Instant::now() < deadline, "no {what}: {}", screen(app, id));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Asks on a thread of its own.
fn ask(app: &App, method: &'static str, params: Value) -> mpsc::Receiver<Result<Value, String>> {
    let (send, answer) = mpsc::channel();
    let control = app.control.clone();
    std::thread::spawn(move || {
        let _ = send.send(rusterm::control::send_request(&control, method, params));
    });
    answer
}

fn answer(app: &mut App, from: &mpsc::Receiver<Result<Value, String>>) -> Result<Value, String> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        app.harness.take_wake(Duration::from_millis(5));
        if let Ok(answer) = from.try_recv() {
            return answer;
        }
        assert!(Instant::now() < deadline, "no answer");
    }
}

/// The user goes to the tab.
fn show(app: &mut App, id: u64) {
    support::slow_app::command(&mut app.harness, "]", true);
    support::slow_app::wait(&mut app.harness, "the tab", |h| {
        !support::slow_app::grid(h, id).trim().is_empty()
    });
}

/// The user types in the tab that is shown.
fn key(app: &mut App, text: &str) {
    let runtime = app.harness.runtime_mut();
    runtime.dispatch(Event::Text(text.into())).expect("a key");
}

fn send(app: &mut App, id: u64, text: &str) -> Result<Value, String> {
    let asked = ask(app, "tab.send", json!({"session_id": id, "text": text}));
    answer(app, &asked)
}

#[test]
fn a_draft_stays_and_the_message_is_sent_alone_also_while_claude_works() {
    let mut app = open(
        "draft",
        &["draft=my draft", "draft=my draft;working;inline", ""],
    );
    for (id, draft) in [
        (1, json!("restored")),
        (2, json!("restored")),
        (3, json!(null)),
    ] {
        let sent = send(&mut app, id, "the message").expect("sent");
        assert_eq!(sent["sent"], true);
        assert_eq!(sent["session_id"], id);
        assert_eq!(sent["draft"], draft, "{sent}");
        let screen = screen(&app, id);
        assert!(screen.contains("SENT<the message>"), "{screen}");
        assert_eq!(screen.matches("SENT<").count(), 1, "{screen}");
        assert_eq!(screen.contains("❯ my draft"), id < 3, "{screen}");
        assert!(!screen.contains("draft stashed"), "{screen}");
    }
}

/// The clipboard of the test has no text, so ⌘V is an empty paste (#301).
#[test]
fn a_picture_that_was_pasted_is_a_draft() {
    let mut app = open("picture", &[""]);
    show(&mut app, 1);
    support::slow_app::command(&mut app.harness, "v", false);
    let sent = send(&mut app, 1, "the message").expect("sent");
    assert_eq!(sent["draft"], "restored", "{sent}");
    let screen = screen(&app, 1);
    assert!(screen.contains("SENT<the message>"), "{screen}");
    assert_eq!(screen.matches("SENT<").count(), 1, "{screen}");
    assert!(screen.contains("❯ [Image #1]"), "{screen}");
}

/// #379: the text is in the box, and the tab is closed before the Enter.
#[test]
fn a_tab_closed_before_the_enter_says_that_the_text_can_stand_there() {
    let mut app = open("closed", &[""]);
    show(&mut app, 1);
    let writes = app.daemon.asked("write_user", Some(1));
    // The gate: the paste waits, then the first look behind it.
    app.daemon.hold(&["write_user"], Duration::from_secs(60));
    let asked = ask(
        &app,
        "tab.send",
        json!({"session_id": 1, "text": "the message"}),
    );
    let deadline = Instant::now() + PATIENCE;
    while app.daemon.asked("write_user", Some(1)) == writes {
        assert!(Instant::now() < deadline, "nothing is typed");
        app.harness.take_wake(Duration::from_millis(5));
    }
    app.daemon.hold(&["snapshot"], Duration::from_secs(60));
    app.daemon.let_through("write_user");
    until(&app, 1, "the text", |s| s.contains("❯ the message"));
    support::slow_app::command(&mut app.harness, "w", false);
    let error = answer(&mut app, &asked).expect_err("not sent");
    app.daemon.release();
    assert!(error.contains("Enter was not pressed"), "{error}");
    assert!(error.contains("still be in the input box"), "{error}");
    let screen = screen(&app, 1);
    assert!(screen.contains("❯ the message"), "{screen}");
    assert!(!screen.contains("SENT<"), "{screen}");
}

/// #375: the stand-in was started from a shell, stopped with Ctrl+Z and
/// brought back with `fg`. It does not report again.
#[test]
fn a_draft_stays_after_ctrl_z_and_fg() {
    empty_home();
    let app = App::with("stopped", Clipboard::memory(), |client| {
        let mut shell = SpawnOptions::new("/bin/bash", "/")
            .args(["--norc", "--noprofile", "-i"])
            .env("PATH", "/usr/bin:/bin")
            .env("PS1", "$ ")
            .env("HISTFILE", "/dev/null");
        shell.alone();
        for options in [sh(ECHO), shell] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    let mut app = app;
    let type_in = |app: &App, keys: &str| app.direct.write_user(1, keys.as_bytes()).expect("keys");
    let claude_reports = |app: &App, there: bool| {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let status = app.direct.program_status(1).expect("status").status;
            if status.and_then(|status| status.app).is_some() == there {
                return;
            }
            assert!(Instant::now() < deadline, "{there}: {}", screen(app, 1));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let me = std::env::current_exe().expect("this test");
    let line = format!(
        "FAKE='job;once;draft=my draft' '{}' --exact stand_in --ignored --nocapture\r",
        me.display()
    );
    type_in(&app, &line);
    until(&app, 1, "Claude Code", |s| s.contains("❯ my draft"));
    claude_reports(&app, true);

    type_in(&app, "\x1a");
    until(&app, 1, "the shell", |s| s.contains("Stopped"));
    claude_reports(&app, false);
    // The tab is a shell: the text goes to it, as before.
    let sent = send(&mut app, 1, "echo at-$((40+2))").expect("sent");
    assert_eq!(sent["draft"], json!(null), "{sent}");
    until(&app, 1, "the line", |s| s.contains("at-42"));

    type_in(&app, "fg\r");
    claude_reports(&app, true);
    until(&app, 1, "the draft", |s| s.contains("❯ my draft"));
    let sent = send(&mut app, 1, "the message").expect("sent");
    assert_eq!(sent["draft"], "restored", "{sent}");
    let screen = screen(&app, 1);
    assert!(screen.contains("SENT<the message>"), "{screen}");
    assert_eq!(screen.matches("SENT<").count(), 1, "{screen}");
    assert!(screen.contains("❯ my draft"), "{screen}");
}

/// What is typed meanwhile goes on with the draft.
#[test]
fn keys_of_the_user_stay_behind_the_message() {
    let mut app = open("keys", &["draft=my draft"]);
    show(&mut app, 1);
    let before = app.daemon.asked("write_user", Some(1));
    // The message stops at its first write until the keys are handed over. A
    // look is not held: a slow one is a reason to refuse.
    app.daemon.hold(&["write_user"], Duration::from_secs(60));
    let asked = ask(
        &app,
        "tab.send",
        json!({"session_id": 1, "text": "the message"}),
    );
    // The window has taken the message when it types for it.
    let deadline = Instant::now() + PATIENCE;
    while app.daemon.asked("write_user", Some(1)) == before {
        assert!(Instant::now() < deadline, "nothing is typed");
        app.harness.take_wake(Duration::from_millis(5));
    }
    for letter in [" ", "g", "o", "e", "s"] {
        key(&mut app, letter);
    }
    app.daemon.release();
    let sent = answer(&mut app, &asked).expect("sent");
    assert_eq!(sent["draft"], "restored", "{sent}");
    until(&app, 1, "the whole draft", |s| {
        s.contains("❯ my draft goes")
    });
    assert!(screen(&app, 1).contains("SENT<the message>"));
}

/// Claude Code has not drawn them yet when the message gets its turn.
#[test]
fn letters_typed_right_before_the_message_are_a_draft() {
    let mut app = open("letters", &["lag=100"]);
    show(&mut app, 1);
    // So the message is in the queue when the letters are written.
    app.daemon.hold(&["write_user"], Duration::from_millis(300));
    key(&mut app, "ok");
    let sent = send(&mut app, 1, "a\nb\nc\nd\ne\nf").expect("sent");
    assert_eq!(sent["draft"], "restored", "{sent}");
    let screen = screen(&app, 1);
    assert!(screen.contains("SENT<a|b|c|d|e|f>"), "{screen}");
    assert!(screen.contains("❯ ok"), "{screen}");
}

/// The stand-in takes and draws keys only when the test has opened it. So it
/// is as late as the test says, on a fast machine and on a slow one.
struct Gate(PathBuf);

impl Gate {
    fn closed(tag: &str) -> Self {
        let name = format!("gate-{}-{tag}", std::process::id());
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    fn setup(&self) -> String {
        format!("gate={}", self.0.display())
    }

    fn open(&self) {
        std::fs::write(&self.0, "").expect("the gate");
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

const NOT_SEEN: &str = "not to be seen in the input box yet";

/// Much later than two looks at the box are apart (#265).
#[test]
fn letters_that_are_drawn_much_later_are_a_draft() {
    let gate = Gate::closed("late");
    let mut app = open("late", &[&gate.setup()]);
    show(&mut app, 1);
    let writes = app.daemon.asked("write_user", Some(1));
    key(&mut app, "ok");
    let text = "a\nb\nc\nd\ne\nf";
    let looks = app.daemon.asked("snapshot", Some(1));
    let asked = ask(&app, "tab.send", json!({"session_id": 1, "text": text}));
    // Two looks were enough when only their distance counted.
    let (start, deadline) = (Instant::now(), Instant::now() + PATIENCE);
    while app.daemon.asked("snapshot", Some(1)) < looks + 5
        || start.elapsed() < Duration::from_millis(600)
    {
        assert!(Instant::now() < deadline, "nobody looks at the box");
        app.harness.take_wake(Duration::from_millis(5));
    }
    let typed = app.daemon.asked("write_user", Some(1));
    assert_eq!(typed, writes + 1, "typed behind letters that are not drawn");

    gate.open();
    let sent = answer(&mut app, &asked).or_else(|error| {
        // The machine stood still for seconds: said, and sent again.
        assert!(error.contains(NOT_SEEN), "{error}");
        send(&mut app, 1, text)
    });
    let sent = sent.expect("sent");
    assert_eq!(sent["draft"], "restored", "{sent}");
    let screen = screen(&app, 1);
    assert!(screen.contains("SENT<a|b|c|d|e|f>"), "{screen}");
    assert!(screen.contains("❯ ok"), "{screen}");
}

#[test]
fn a_claude_that_does_not_draw_gets_no_message_and_the_sender_hears_why() {
    let gate = Gate::closed("never");
    let mut app = open("never", &[&gate.setup()]);
    show(&mut app, 1);
    let writes = app.daemon.asked("write_user", Some(1));
    key(&mut app, "ok");
    let error = send(&mut app, 1, "the message").expect_err("not sent");
    assert!(error.contains(NOT_SEEN), "{error}");
    let typed = app.daemon.asked("write_user", Some(1));
    assert_eq!(typed, writes + 1, "only the letters of the user");

    gate.open();
    until(&app, 1, "the letters", |s| s.contains("❯ ok"));
    assert!(!screen(&app, 1).contains("the message"));
    let sent = send(&mut app, 1, "the message").expect("sent");
    assert_eq!(sent["draft"], "restored", "{sent}");
}

#[test]
fn with_a_stash_of_the_user_nothing_is_touched_and_the_sender_hears_why() {
    let mut app = open("stash", &["draft=newer;stash=older"]);
    let start = Instant::now();
    let error = send(&mut app, 1, "the message").expect_err("not sent");
    assert!(error.starts_with("not sent: "), "{error}");
    assert!(error.contains("stashed"), "{error}");
    let took = start.elapsed();
    assert!(took > Duration::from_secs(4), "it did not wait: {took:?}");
    assert!(took < Duration::from_secs(13), "too late: {took:?}");
    let screen = screen(&app, 1);
    assert!(screen.contains("❯ newer"), "{screen}");
    assert!(screen.contains("draft stashed"), "{screen}");
    assert!(!screen.contains("the message"), "{screen}");
}

/// The user answers in the same tab while the message waits, and other
/// commands go on.
#[test]
fn a_message_waits_for_a_question_and_blocks_nobody() {
    let mut app = open("question", &["question"]);
    show(&mut app, 1);
    let asked = ask(
        &app,
        "tab.send",
        json!({"session_id": 1, "text": "the message"}),
    );
    let end = Instant::now() + Duration::from_millis(700);
    while Instant::now() < end {
        app.harness.take_wake(Duration::from_millis(5));
    }
    assert!(asked.try_recv().is_err(), "it waits");
    app.ask("tab.list");
    assert!(asked.try_recv().is_err(), "the list came first");
    assert!(!screen(&app, 1).contains("ANSWER"), "{}", screen(&app, 1));

    key(&mut app, "1");
    answer(&mut app, &asked).expect("sent");
    let screen = screen(&app, 1);
    assert!(screen.contains("SENT<ANSWER '1'>"), "{screen}");
    assert!(screen.contains("SENT<the message>"), "{screen}");
}

/// The box never shows an answer that another tab has sent.
#[test]
fn an_answer_of_another_tab_does_not_stop_the_next_message() {
    let mut app = open("answer", &["question"]);
    let params = json!({"session_id": 1, "text": "1", "enter": false});
    let asked = ask(&app, "tab.send", params);
    answer(&mut app, &asked).expect("typed");
    until(&app, 1, "the answer", |s| s.contains("SENT<ANSWER '1'>"));
    send(&mut app, 1, "the message").expect("sent");
    let screen = screen(&app, 1);
    assert!(screen.contains("SENT<the message>"), "{screen}");
}

#[test]
fn a_message_to_all_has_one_result_for_each_tab() {
    let mut app = open("all", &["draft=my draft", "draft=newer;stash=older"]);
    let asked = ask(
        &app,
        "msg.send",
        json!({"to": "@all", "message": "hello", "from_label": "me"}),
    );
    let sent = answer(&mut app, &asked).expect("an answer");
    let all = sent["deliveries"].as_array().expect("deliveries");
    let of = |id: u64| {
        all.iter()
            .find(|one| one["session_id"] == id)
            .unwrap_or_else(|| panic!("no tab {id}: {sent}"))
    };
    assert_eq!(all.len(), 3, "{sent}");
    assert_eq!(of(0)["status"], "delivered");
    assert_eq!(of(1)["status"], "delivered");
    assert_eq!(of(1)["draft"], "restored");
    // A Claude with two drafts now stays queued per docs/message-queue.md.
    assert_eq!(of(2)["status"], "queued");
    assert!(of(2)["reason"].as_str().unwrap().contains("stashed"));
    assert!(screen(&app, 1).contains("SENT<[Message from me] hello>"));

    let history = app.call("msg.history", json!({"session_id": 2}));
    assert_eq!(history["messages"][0]["status"], "queued", "{history}");
}

/// It types on purpose what it is told, as before.
#[test]
fn without_enter_the_text_goes_into_the_box() {
    let mut app = open("no-enter", &["draft=my draft"]);
    let asked = ask(
        &app,
        "tab.send",
        json!({"session_id": 1, "text": " and more", "enter": false}),
    );
    answer(&mut app, &asked).expect("typed");
    until(&app, 1, "the longer draft", |s| {
        s.contains("❯ my draft and more")
    });
    // An Enter alone submits what is there.
    send(&mut app, 1, "").expect("typed");
    until(&app, 1, "the draft as a message", |s| {
        s.contains("SENT<my draft and more>")
    });
}

/// With Enter or without: the box gets the blank and one Backspace, and nothing
/// of the message.
#[test]
fn a_box_that_does_not_react_gets_no_message() {
    let mut app = open("deaf", &["deaf", "deaf"]);
    for (id, enter) in [(1, true), (2, false)] {
        let typed = app.daemon.asked("write_user", Some(id));
        let params = json!({"session_id": id, "text": "one\ntwo", "enter": enter});
        let asked = ask(&app, "tab.send", params);
        let refused = answer(&mut app, &asked).expect_err("not typed");
        assert!(refused.contains("the message was not typed"), "{refused}");
        assert_eq!(app.daemon.asked("write_user", Some(id)), typed + 2);
    }
}

/// Several lines go into an empty box only when it reacts.
#[test]
fn without_enter_several_lines_need_a_box_that_reacts() {
    let setups = [
        "deaf",
        "",
        "draft=my draft",
        "no-paste",
        "no-paste;draft=my draft",
    ];
    let mut app = open("lines", &setups);
    let lines = |app: &mut App, id: u64| {
        let params = json!({"session_id": id, "text": "one\ntwo", "enter": false});
        let asked = ask(app, "tab.send", params);
        answer(app, &asked)
    };
    let refused = lines(&mut app, 1).expect_err("not typed");
    assert!(refused.contains("the message was not typed"), "{refused}");
    assert_eq!(lines(&mut app, 2).expect("typed")["sent"], true);
    assert_eq!(lines(&mut app, 3).expect("typed")["sent"], true);
    until(&app, 2, "the lines", |s| s.contains("❯ one\n  two"));
    until(&app, 3, "the longer draft", |s| {
        s.contains("❯ my draftone\n  two")
    });
    assert!(!screen(&app, 2).contains("SENT<"));
    // Without bracketed paste the box counts as not readable.
    for id in [4, 5] {
        let refused = lines(&mut app, id).expect_err("not typed");
        assert!(refused.contains("cannot be read"), "{refused}");
        assert!(!screen(&app, id).contains("two"), "{}", screen(&app, id));
    }
}

/// What a look says is old when it took longer than 200 ms.
#[test]
fn a_message_waits_until_the_looks_are_fast_enough() {
    let mut app = open("slow", &[""]);
    app.daemon.hold(&["snapshot"], Duration::from_millis(300));
    let before = app.daemon.asked("snapshot", Some(1));
    let typed = app.daemon.asked("write_user", Some(1));
    let message = json!({"session_id": 1, "text": "the message"});
    let asked = ask(&app, "tab.send", message);
    let deadline = Instant::now() + PATIENCE;
    // One try has five looks.
    while app.daemon.asked("snapshot", Some(1)) < before + 7 {
        assert!(Instant::now() < deadline, "no second try");
        app.harness.take_wake(Duration::from_millis(5));
    }
    assert_eq!(app.daemon.asked("write_user", Some(1)), typed);
    app.daemon.release();
    assert_eq!(answer(&mut app, &asked).expect("sent")["sent"], true);
    until(&app, 1, "the message", |s| s.contains("SENT<the message>"));
}

/// A text that did not arrive needs a new look before it is typed again, so it
/// is not repeated. One that did arrive goes on.
#[test]
fn a_message_is_not_typed_again_when_the_connection_breaks() {
    let mut app = open("cut", &["", ""]);
    for (id, when) in [(1, Cut::Before), (2, Cut::After)] {
        app.daemon.cut("write_user", when);
        let message = json!({"session_id": id, "text": "the message"});
        let asked = ask(&app, "tab.send", message);
        let answer = answer(&mut app, &asked);
        if id == 1 {
            let why = answer.expect_err("not repeated");
            assert!(why.contains("the connection was lost"), "{why}");
            assert!(!screen(&app, id).contains("the message"));
        } else {
            assert_eq!(answer.expect("sent")["sent"], true);
            until(&app, id, "the message", |s| s.contains("SENT<the message>"));
        }
    }
}

#[test]
fn a_sender_that_goes_away_takes_its_message_with_it() {
    let mut app = open("gone", &["question"]);
    show(&mut app, 1);
    let mut stream = UnixStream::connect(&app.control).expect("connect");
    let request = json!({
        "id": 1, "method": "tab.send",
        "params": {"session_id": 1, "text": "the message"},
    });
    writeln!(stream, "{request}").expect("write");
    let serve = |app: &mut App, span: u64| {
        let end = Instant::now() + Duration::from_millis(span);
        while Instant::now() < end {
            app.harness.take_wake(Duration::from_millis(5));
        }
    };
    serve(&mut app, 500);
    drop(stream);
    serve(&mut app, 800);
    key(&mut app, "1");
    until(&app, 1, "the answer", |s| s.contains("SENT<ANSWER '1'>"));
    serve(&mut app, 1000);
    assert!(!screen(&app, 1).contains("the message"));
}

/// The message waits behind a key that `rustermd` does not answer. It is not
/// typed later, so the sender can send it again.
#[test]
fn a_message_that_never_had_its_turn_is_said_to_be_not_typed() {
    let mut app = open("no-turn", &[""]);
    show(&mut app, 1);
    let before = app.daemon.asked("write_user", Some(1));
    app.daemon.hold(&["write_user"], Duration::from_secs(60));
    key(&mut app, "x");
    let deadline = Instant::now() + PATIENCE;
    while app.daemon.asked("write_user", Some(1)) == before {
        assert!(Instant::now() < deadline, "no key");
        std::thread::sleep(Duration::from_millis(5));
    }
    let error = send(&mut app, 1, "the message").expect_err("a time-out");
    assert!(error.contains("nothing was typed"), "{error}");
    app.daemon.release();
    until(&app, 1, "the key", |s| s.contains('x'));
    app.serve(Duration::from_millis(1500));
    assert!(!screen(&app, 1).contains("the message"));
}

/// Runs in a tab: `AGY` says how it starts.
#[test]
#[ignore = "the stand-in for Antigravity CLI"]
fn stand_in_agy() {
    let Ok(setup) = std::env::var("AGY") else {
        return;
    };
    let mut agy = FakeAgy::default();
    // It reports the end of a turn and goes, as when it is killed.
    if setup == "killed" {
        print!("\x1b]7501;app=antigravity:state=done\x07");
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_millis(500));
        return;
    }
    // It has not reported yet, and writes down what reaches it.
    // `stale`: the report of another program is still there.
    if matches!(setup.as_str(), "silent" | "stale") {
        if setup == "stale" {
            print!("\x1b]7501;app=codex:state=done\x07");
        }
        // On a line of its own, also behind what a run before it left.
        print!("\r\nAntigravity CLI starts\r\n");
        let mut bytes = [0; 65536];
        loop {
            let _ = std::io::stdout().flush();
            match std::io::stdin().read(&mut bytes) {
                Ok(n @ 1..) => print!("GOT<{}>", bytes[..n].escape_ascii()),
                _ => return,
            }
        }
    }
    let mut ignore_first_enter = false;
    match setup.split_once('=') {
        Some(("draft", text)) => agy.key(text.as_bytes()),
        _ if setup == "question" => agy.asks = Some("permission"),
        _ if setup == "ignore-first-enter" => {
            agy.ignores_enter = true;
            ignore_first_enter = true;
        }
        _ => assert_eq!(setup, ""),
    }
    let mut bytes = [0; 65536];
    loop {
        agy.columns = columns();
        let mut out = std::io::stdout();
        let _ = out.write_all(agy.screen().as_bytes());
        let _ = out.flush();
        match std::io::stdin().read(&mut bytes) {
            Ok(n @ 1..) => {
                agy.key(&bytes[..n]);
                if ignore_first_enter && bytes[..n].contains(&b'\r') {
                    agy.ignores_enter = false;
                    ignore_first_enter = false;
                }
            }
            _ => return,
        }
    }
}

fn columns() -> usize {
    // SAFETY: the call fills a plain struct that is ours.
    let columns = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        libc::ioctl(0, libc::TIOCGWINSZ, &mut size);
        size.ws_col
    };
    usize::from(columns)
}

fn agy(setup: &str) -> SpawnOptions {
    let me = std::env::current_exe().expect("this test");
    sh(&format!(
        "stty raw -echo; exec '{}' --exact stand_in_agy --ignored --nocapture",
        me.display()
    ))
    .env("AGY", setup)
}

#[test]
fn agy_gets_a_message_once_and_a_draft_or_a_question_is_left_alone() {
    empty_home();
    let mut app = App::with("agy", Clipboard::memory(), |client| {
        let tabs = [sh(ECHO), agy(""), agy("draft=mine"), agy("question")];
        for options in tabs {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    for id in 1..=3 {
        until(&app, id, "agy", |text| text.contains("Antigravity CLI"));
    }

    // First send a two-line message via `msg.send` while `agy` is idle:
    // it arrives once and transitions the stand-in `agy` into `working`.
    let asked = ask(
        &app,
        "msg.send",
        json!({"to": "1", "message": "hello\nthere"}),
    );
    let sent = answer(&mut app, &asked).expect("an answer");
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let text = screen(&app, 1);
    assert!(
        text.contains("SENT<[Message from rusterm] hello|there>"),
        "{text}"
    );
    assert_eq!(text.matches("SENT<").count(), 1, "{text}");

    // `tab.send` writes live input immediately while `agy` is working.
    let sent = send(&mut app, 1, "one\ntwo").expect("sent");
    assert_eq!(sent["sent"], true, "{sent}");
    let text = screen(&app, 1);
    assert!(text.contains("SENT<one|two>"), "{text}");
    assert_eq!(text.matches("SENT<").count(), 2, "{text}");

    // While `agy` is working, `msg.send` queues instead of interrupting.
    let asked = ask(
        &app,
        "msg.send",
        json!({"to": "1", "message": "while\nbusy"}),
    );
    let sent = answer(&mut app, &asked).expect("an answer");
    assert_eq!(sent["deliveries"][0]["status"], "queued", "{sent}");
    let text = screen(&app, 1);
    assert!(!text.contains("while|busy>"), "{text}");
    assert_eq!(text.matches("SENT<").count(), 2, "{text}");

    let error = send(&mut app, 2, "the message").expect_err("a draft");
    assert!(error.contains("has a draft"), "{error}");
    assert!(screen(&app, 2).contains("> mine"), "{}", screen(&app, 2));

    let error = send(&mut app, 3, "the message").expect_err("a question");
    assert!(error.contains("waits for an answer"), "{error}");
    let text = screen(&app, 3);
    assert!(text.contains("Run this command?"), "{text}");
    assert!(!text.contains("the message"), "{text}");
}

#[test]
fn an_agy_that_has_not_reported_gets_nothing() {
    empty_home();
    // The name of the program is what tells: `agy`, or what Homebrew starts.
    let folder = std::env::temp_dir().join(format!("rusterm-agy-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("a folder");
    let programs = ["agy", "antigravity"].map(|name| {
        let named = folder.join(name);
        // A link would run under the name of its target.
        std::fs::copy(std::env::current_exe().expect("this test"), &named).expect("a copy");
        format!(
            "stty raw -echo; exec '{}' --exact stand_in_agy --ignored --nocapture",
            named.display()
        )
    });
    // Each run is a job of its own, as in a shell of the user.
    let (first, args) = (
        folder.join("agy").display().to_string(),
        "--exact stand_in_agy --ignored --nocapture",
    );
    let again = format!(
        "stty raw -echo; set -m; AGY=killed '{first}' {args}; AGY=silent '{first}' {args}; :"
    );
    let mut app = App::with("agy-starts", Clipboard::memory(), |client| {
        let [first, second] = programs.each_ref().map(|p| sh(p).env("AGY", "silent"));
        let stale = sh(&programs[0]).env("AGY", "stale");
        for options in [sh(ECHO), first, second, stale, sh(&again)] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    // Without a report the window writes by itself, and with the report of
    // another program it hands the message over at once. Both look who runs.
    for id in 1..=4 {
        until(&app, id, "agy", |text| {
            text.contains("Antigravity CLI starts")
        });
        let error = send(&mut app, id, "the message").expect_err("no report yet");
        assert!(error.contains("has not reported"), "{error}");
        let asked = ask(
            &app,
            "msg.send",
            json!({"to": id.to_string(), "message": "the message"}),
        );
        let sent = answer(&mut app, &asked).expect("an answer");
        assert_eq!(sent["deliveries"][0]["status"], "failed", "{sent}");
        assert!(!screen(&app, id).contains("GOT<"), "{}", screen(&app, id));
    }
    std::fs::remove_dir_all(&folder).expect("removed");
}

/// Runs in a tab: `CODEX` says how it starts.
#[test]
#[ignore = "the stand-in for Codex CLI"]
fn stand_in_codex() {
    let Ok(setup) = std::env::var("CODEX") else {
        return;
    };
    let show = |text: &str| {
        print!("{text}");
        let _ = std::io::stdout().flush();
    };
    let mut codex = FakeCodex::default();
    match setup.as_str() {
        // As one that was killed: its last report stays.
        "killed" => return show("\x1b]7501;app=codex:state=done\x07"),
        // Another agent that is a `node`, with a `codex` below it that serves
        // it: the message is for the agent.
        "serves" => {
            let program = std::env::var("BELOW").expect("the program");
            let mut child = std::process::Command::new(program)
                .args(["--exact", "stand_in_codex", "--ignored", "--nocapture"])
                .env("CODEX", "child")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("the program");
            show("\x1b]7501;app=other-agent:state=idle\x07\r\nOpenAI Codex serves\r\n");
            let mut bytes = [0; 65536];
            while let Ok(n @ 1..) = std::io::stdin().read(&mut bytes) {
                show(&format!("GOT<{}>", bytes[..n].escape_ascii()));
            }
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        "child" => return std::thread::sleep(Duration::from_secs(120)),
        // The wrapper of npm: `node`, with the program below it.
        "wrapper" => {
            let program = std::env::var("BELOW").expect("the program");
            let status = std::process::Command::new(program)
                .args(["--exact", "stand_in_codex", "--ignored", "--nocapture"])
                .env("CODEX", "silent")
                .status()
                .expect("the program");
            assert!(status.success());
            return;
        }
        // The box is there, and its first report is not. `late`: the question
        // about the folder comes 2 s later.
        "silent" | "stale" | "late" => {
            if setup == "stale" {
                show("\x1b]7501;app=antigravity:state=done\x07");
            }
            show(&codex.screen_without_report());
            if setup == "late" {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    codex.asks = true;
                    print!("{}", codex.screen());
                    let _ = std::io::stdout().flush();
                });
            }
            let mut bytes = [0; 65536];
            loop {
                match std::io::stdin().read(&mut bytes) {
                    Ok(n @ 1..) => show(&format!("GOT<{}>", bytes[..n].escape_ascii())),
                    _ => return,
                }
            }
        }
        _ => assert_eq!(setup, ""),
    }
    let mut bytes = [0; 65536];
    loop {
        codex.columns = columns();
        show(&codex.screen());
        match std::io::stdin().read(&mut bytes) {
            Ok(n @ 1..) => codex.key(&bytes[..n]),
            _ => return,
        }
    }
}

/// A folder with copies of this test under the names of programs.
fn programs(folder: &str, names: &[&str]) -> std::path::PathBuf {
    let folder = std::env::temp_dir().join(format!("rusterm-{folder}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("a folder");
    for name in names {
        // A link would run under the name of its target.
        let me = std::env::current_exe().expect("this test");
        std::fs::copy(me, folder.join(name)).expect("a copy");
    }
    folder
}

#[test]
fn codex_gets_a_message_once() {
    empty_home();
    let me = std::env::current_exe().expect("this test");
    let run = format!(
        "stty raw -echo; exec '{}' --exact stand_in_codex --ignored --nocapture",
        me.display()
    );
    let mut app = App::with("codex", Clipboard::memory(), |client| {
        for options in [sh(ECHO), sh(&run).env("CODEX", "")] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    until(&app, 1, "codex", |text| text.contains("OpenAI Codex"));

    let sent = send(&mut app, 1, "one\ntwo").expect("sent");
    assert_eq!(sent["sent"], true, "{sent}");
    let asked = ask(
        &app,
        "msg.send",
        json!({"to": "1", "message": "!see @file"}),
    );
    let sent = answer(&mut app, &asked).expect("an answer");
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let sent = send(&mut app, 1, "!touch x").expect("sent");
    assert_eq!(sent["sent"], true, "{sent}");
    let text = screen(&app, 1);
    assert!(text.contains("SENT<one|two>"), "{text}");
    assert!(text.contains("!see @file>"), "{text}");
    assert!(text.contains("SENT<!touch x>"), "{text}");
}

/// The box that `codex` draws before its first report proves nothing: the
/// question about the folder can follow. A report that an earlier run or
/// another program has left does not count.
#[test]
fn a_codex_that_has_not_reported_gets_nothing() {
    empty_home();
    let folder = programs("codex-starts", &["codex", "node"]);
    let codex = folder.join("codex").display().to_string();
    let node = folder.join("node").display().to_string();
    let args = "--exact stand_in_codex --ignored --nocapture";
    let alone = |program: &str| format!("stty raw -echo; exec '{program}' {args}");
    // Each run is a job of its own, as in a shell of the user.
    let again = format!(
        "stty raw -echo; set -m; CODEX=killed '{codex}' {args}; CODEX=silent '{codex}' {args}; :"
    );
    let mut app = App::with("codex-starts", Clipboard::memory(), |client| {
        let tabs = [
            sh(ECHO),
            sh(&alone(&codex)).env("CODEX", "silent"),
            sh(&alone(&codex)).env("CODEX", "stale"),
            sh(&again),
            sh(&alone(&node))
                .env("CODEX", "wrapper")
                .env("BELOW", codex.as_str()),
            sh(&alone(&codex)).env("CODEX", "late"),
        ];
        for options in tabs {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
        let serves = sh(&alone(&node))
            .env("CODEX", "serves")
            .env("BELOW", codex.as_str());
        let tab = SpawnSessionRequest::from_options("w".into(), serves, false);
        client.spawn_session(tab).expect("spawn");
    });
    until(&app, 6, "the node", |text| text.contains("serves"));
    send(&mut app, 6, "for the node").expect("it is not codex");
    until(&app, 6, "the message", |text| {
        text.replace('\n', "").contains("for the node")
    });
    let refused = |app: &mut App, id: u64, why: &str| {
        let error = send(app, id, "the message").expect_err("nothing to type into");
        assert!(error.contains(why), "{id}: {error}");
        let asked = ask(
            app,
            "msg.send",
            json!({"to": id.to_string(), "message": "the message"}),
        );
        let sent = answer(app, &asked).expect("an answer");
        assert_eq!(sent["deliveries"][0]["status"], "failed", "{id}: {sent}");
        let text = screen(app, id);
        assert!(!text.contains("GOT<"), "{id}: {text}");
    };
    // The late one first: its question is not there yet. The message is tried
    // while it comes up, and afterwards.
    until(&app, 5, "codex", |text| text.contains("OpenAI Codex"));
    send(&mut app, 5, "the message").expect_err("no report, then a question");
    until(&app, 5, "the question", |text| {
        text.contains("Yes, proceed")
    });
    // `id = 5` has reported `blocked:kind=permission` (Waiting), so `tab.send`
    // refuses while `msg.send` queues without typing (docs/message-queue.md).
    let error = send(&mut app, 5, "the message").expect_err("nothing to type into");
    assert!(error.contains("waits for an answer"), "{error}");
    let asked = ask(
        &app,
        "msg.send",
        json!({"to": "5", "message": "the message"}),
    );
    let sent = answer(&mut app, &asked).expect("an answer");
    assert_eq!(sent["deliveries"][0]["status"], "queued", "{sent}");
    let text = screen(&app, 5);
    assert!(!text.contains("GOT<"), "5: {text}");
    for id in 1..=4 {
        until(&app, id, "codex", |text| text.contains("OpenAI Codex"));
        refused(&mut app, id, "has not reported");
    }
    std::fs::remove_dir_all(&folder).expect("removed");
}

#[test]
fn hidden_tab_gets_queued_message_once_draft_is_cleared() {
    empty_home();
    // Tab 0 stays visible in the foreground; tab 1 stays hidden in the background.
    let mut app = App::with("hidden-draft", Clipboard::memory(), |client| {
        for options in [sh(ECHO), agy("draft=mine")] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    until(&app, 1, "agy", |text| text.contains("Antigravity CLI"));

    let asked = ask(
        &app,
        "msg.send",
        json!({"to": "1", "message": "after draft"}),
    );
    let sent = answer(&mut app, &asked).expect("an answer");
    assert_eq!(sent["deliveries"][0]["status"], "queued", "{sent}");

    // Clear the draft directly in rustermd while tab 1 stays hidden.
    app.direct.write_user(1, &[0x7f; 4]).expect("clear draft");
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        app.harness.take_wake(Duration::from_millis(50));
        let text = screen(&app, 1);
        if text.contains("SENT<[Message from rusterm] after draft>") {
            assert_eq!(text.matches("SENT<").count(), 1, "{text}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "hidden tab never received queued message after draft was cleared:\n{text}"
        );
    }
}

/// Stand-in helper that optionally emits an OSC 7501 report or session file,
/// waits until `STOP_FILE` appears, and then exits back to the parent shell.
#[test]
#[ignore = "helper run inside a tab"]
fn stand_in_socket_target() {
    let Ok(stop_file) = std::env::var("STOP_FILE") else {
        return;
    };
    let ready_file = std::env::var("READY_FILE").expect("READY_FILE");
    let report = std::env::var("REPORT").unwrap_or_default();
    let session_file = std::env::var("SESSION_FILE").ok();
    let mut created = None;
    if let Some(dir) = session_file {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("sessions dir");
        let pid = std::process::id();
        let path = dir.join(format!("{pid}.json"));
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_millis() as u64;
        let body = json!({
            "pid": pid,
            "sessionId": format!("test-sess-{pid}"),
            "startedAt": started_at,
        });
        std::fs::write(&path, body.to_string()).expect("session file");
        created = Some(path);
    }
    if !report.is_empty() {
        let screen = match report.as_str() {
            "claude-code" => FakeClaude::default().screen(),
            "antigravity" => FakeAgy::default().screen(),
            "codex" => FakeCodex::default().screen(),
            other => format!("\x1b[?2004h\x1b]7501;app={other}:state=idle\x07"),
        };
        let mut out = std::io::stdout();
        let _ = out.write_all(screen.as_bytes());
        let _ = out.flush();
    } else {
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\x1b[?2004hwaiting\r\n");
        let _ = out.flush();
    }
    std::fs::write(&ready_file, b"ready").expect("ready file");
    let stop_path = PathBuf::from(stop_file);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !stop_path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some(path) = created {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn msg_send_delivers_nothing_to_shell_after_target_exits_while_held() {
    empty_home();
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let sessions_dir = home.join(".claude/sessions");
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msg-send-held-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    let folder = programs("msg-send-held", &["claude", "agy", "codex"]);

    let cases = [
        ("claude-unreported", "claude", "", true),
        ("claude-reported", "claude", "claude-code", false),
        ("agy-reported", "agy", "antigravity", false),
        ("codex-reported", "codex", "codex", false),
    ];

    for (label, bin_name, report, use_session_file) in cases {
        let case_dir = root.join(label);
        std::fs::create_dir_all(&case_dir).expect("case dir");
        let ready = case_dir.join("ready");
        let stop = case_dir.join("stop");
        let shell_ready = case_dir.join("shell_ready");
        let shell_log = case_dir.join("shell.log");
        let bin = folder.join(bin_name).display().to_string();
        let script = format!(
            "stty raw -echo; set -m; \
             '{bin}' --exact stand_in_socket_target --ignored --nocapture; \
             printf '\\033]133;A\\007$ \\033]133;B\\007'; \
             echo ok > '{}'; \
             exec /bin/cat > '{}'",
            shell_ready.display(),
            shell_log.display(),
        );
        let mut opts = sh(&script)
            .env("READY_FILE", &ready)
            .env("STOP_FILE", &stop)
            .env("REPORT", report);
        if use_session_file {
            opts = opts.env("SESSION_FILE", &sessions_dir);
        }

        let mut app = App::with(label, Clipboard::memory(), |client| {
            for options in [sh(ECHO), opts] {
                let tab = SpawnSessionRequest::from_options("w".into(), options, false);
                client.spawn_session(tab).expect("spawn");
            }
        });
        let deadline = Instant::now() + PATIENCE;
        while !ready.exists() {
            assert!(Instant::now() < deadline, "{label}: target not ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        if !report.is_empty() {
            let deadline = Instant::now() + PATIENCE;
            while app
                .direct
                .program_status(1)
                .ok()
                .and_then(|s| s.status)
                .is_none_or(|s| s.app.as_deref() != Some(report))
            {
                assert!(Instant::now() < deadline, "{label}: report not visible");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Give WindowTransport's reader thread time to mirror the live report
            // without pumping the UI harness so the tab record stays Shell.
            std::thread::sleep(Duration::from_millis(80));
        }

        let before = app.daemon.asked("snapshot", Some(1));
        app.daemon.hold(&["snapshot"], Duration::from_secs(60));
        let asked = ask(
            &app,
            "msg.send",
            json!({"to": "1", "message": "echo SHOULD_NOT_RUN"}),
        );
        // Let the window handle msg.send and enqueue the message on tab_input.
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.daemon.asked("snapshot", Some(1)) == before && Instant::now() < deadline {
            app.harness.take_wake(Duration::from_millis(5));
        }
        // Exit the target back to the shell while input is held.
        std::fs::write(&stop, b"1").expect("stop");
        let deadline = Instant::now() + PATIENCE;
        while !shell_ready.exists() {
            assert!(Instant::now() < deadline, "{label}: shell not ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Give rustermd time to observe the shell prompt mark.
        std::thread::sleep(Duration::from_millis(100));
        app.daemon.release();

        let sent = answer(&mut app, &asked).expect("answer");
        let shell_bytes = std::fs::read(&shell_log).unwrap_or_default();
        assert_eq!(
            shell_bytes,
            b"",
            "{label}: shell received unexpected bytes: {:?}; reply={sent}",
            String::from_utf8_lossy(&shell_bytes),
        );
        assert_eq!(
            sent["deliveries"][0]["status"], "failed",
            "{label}: expected failed delivery after target exit, got {sent}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn msg_send_reaches_shell_with_stale_agent_report() {
    empty_home();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msg-send-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    let shell_log = root.join("shell.log");
    let script = format!(
        "stty raw -echo; \
         printf '\\033]7501;app=codex:state=done\\007\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'; \
         /bin/cat > '{}'",
        shell_log.display(),
    );
    let mut app = App::with("stale-shell", Clipboard::memory(), |client| {
        for options in [sh(ECHO), sh(&script)] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    let deadline = Instant::now() + PATIENCE;
    while app
        .direct
        .program_status(1)
        .ok()
        .and_then(|s| s.status)
        .is_none_or(|s| s.app.as_deref() != Some("codex"))
        || app.direct.prompt(1).ok() != Some(rusterm::terminal::Prompt::Ready)
    {
        assert!(Instant::now() < deadline, "stale report / prompt not ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(80));

    let asked = ask(
        &app,
        "msg.send",
        json!({"to": "1", "message": "hello shell"}),
    );
    let sent = answer(&mut app, &asked).expect("answer");
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");

    let deadline = Instant::now() + PATIENCE;
    loop {
        let bytes = std::fs::read(&shell_log).unwrap_or_default();
        if String::from_utf8_lossy(&bytes).contains("hello shell") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "shell never received message: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// Measures 200 times with a real `rustermd` and a stand-in the time from the
/// last look (`snapshot` + `program_status`) to the answer of the write, for
/// both looks (before the first byte and before Enter). No limit is asserted.
#[test]
#[ignore = "manual latency measurement (#560 part 2a)"]
fn measure_last_look_to_write_reply_200_times() {
    let sock = PathBuf::from(format!("/tmp/rt-meas-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let server = rusterm::daemon::DaemonServer::start(&sock).expect("daemon");
    let client = rusterm::daemon_client::DaemonClient::connect(&sock).expect("client");
    let options = claude("");
    let req = SpawnSessionRequest::from_options("w".into(), options, false);
    let id = client.spawn_session(req).expect("spawn").id;

    let deadline = Instant::now() + PATIENCE;
    while !client
        .tail_lines(id, 40)
        .unwrap_or_default()
        .join("\n")
        .contains("auto mode")
    {
        assert!(Instant::now() < deadline, "stand-in never drew box");
        std::thread::sleep(Duration::from_millis(10));
    }

    let paste = b"\x1b[200~hi\x1b[201~";
    let enter = b"\r";
    let mut first_look_to_reply = Vec::with_capacity(200);
    let mut enter_look_to_reply = Vec::with_capacity(200);

    for _ in 0..200 {
        // First last look -> first byte write reply.
        let t0 = Instant::now();
        let _ = client.snapshot(id).expect("snapshot 1");
        let _ = client.program_status(id).expect("status 1");
        client.write_user(id, paste).expect("write paste");
        first_look_to_reply.push(t0.elapsed());

        // Second last look -> Enter write reply.
        let t1 = Instant::now();
        let _ = client.snapshot(id).expect("snapshot 2");
        let _ = client.program_status(id).expect("status 2");
        client.write_user(id, enter).expect("write enter");
        enter_look_to_reply.push(t1.elapsed());
    }

    first_look_to_reply.sort();
    enter_look_to_reply.sort();
    let stats = |v: &[Duration]| (v[v.len() / 2], v[v.len() - 1]);
    let (m1, max1) = stats(&first_look_to_reply);
    let (m2, max2) = stats(&enter_look_to_reply);
    println!(
        "MEASURE_200: before_first_byte median={:.3}ms max={:.3}ms | before_enter median={:.3}ms max={:.3}ms",
        m1.as_secs_f64() * 1000.0,
        max1.as_secs_f64() * 1000.0,
        m2.as_secs_f64() * 1000.0,
        max2.as_secs_f64() * 1000.0,
    );

    server.shutdown();
    let _ = std::fs::remove_file(&sock);
}
