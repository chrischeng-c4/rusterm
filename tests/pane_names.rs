//! One name for each pane (#471, `docs/pane-names.md`).

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rusterm::cli::{parse_command, Command};
use rusterm::notify::{Notification, Notifier};
use rusterm::Launch;
use serde_json::{json, Value};
use support::slow_app::{empty_home, wait, App};
use support::slow_daemon::SlowDaemon;
use surface_app::{EditKey, Event};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

fn parsed(items: &[&str]) -> Result<(&'static str, Value), String> {
    let mut argv = vec!["rusterm".to_owned()];
    argv.extend(items.iter().map(|s| (*s).to_owned()));
    match parse_command(&argv, None).expect("a command")? {
        Command::Rpc(call) => Ok((call.method, call.params)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_command_line_takes_names_that_start_with_a_dash() {
    for name in ["dev", "-x", "--help"] {
        let (method, params) = parsed(&["tab", "rename", "3", name]).expect(name);
        assert_eq!(method, "tab.rename");
        assert_eq!(params["session_id"], 3);
        assert_eq!(params["session_name"], name);
    }
    let (_, params) = parsed(&["tab", "open", "--session-name=-x"]).unwrap();
    assert_eq!(params["session_name"], "-x");
    let (_, params) = parsed(&["tab", "open", "--session-name", "-x"]).unwrap();
    assert_eq!(params["session_name"], "-x");
    assert!(parsed(&["tab", "rename", "3"]).is_err());
    let (_, params) = parsed(&["msg", "send", "--", "-x", "text"]).unwrap();
    assert_eq!(params["to"], "-x");
    assert_eq!(params["message"], "text");
    let (_, params) = parsed(&["msg", "send", "dev", "--", "text"]).unwrap();
    assert_eq!(params["message"], "-- text");
    let (_, params) = parsed(&["tab", "status", "--", "-x"]).unwrap();
    assert_eq!(params["target"], "-x");
}

#[test]
fn the_mcp_server_has_the_tool_and_names_for_every_agent() {
    let tools = rusterm::mcp::tool_definitions();
    let tool = |name: &str| {
        let all = tools.as_array().unwrap();
        all.iter().find(|t| t["name"] == name).cloned().expect(name)
    };
    let rename = tool("rusterm_rename_tab");
    assert_eq!(
        rename["inputSchema"]["required"],
        json!(["session_id", "session_name"])
    );
    assert!(tool("rusterm_open_tab")["inputSchema"]["properties"]["session_name"].is_object());
    let new = tool("rusterm_new_worktree");
    let said = new["inputSchema"]["properties"]["session_name"].to_string();
    assert!(!said.contains("Only for claude"), "{said}");
}

#[test]
fn a_tab_is_named_at_its_start_and_renamed_and_found() {
    empty_home();
    let mut app = App::open("pane-names");
    let opened = app.call("tab.open", json!({"session_name": "dev", "focus": false}));
    assert_eq!(opened["session_name"], "dev");
    let id = opened["session_id"].clone();
    app.settle();

    let renamed = app.call(
        "tab.rename",
        json!({"session_id": id, "session_name": "-build"}),
    );
    assert_eq!(renamed["session_name"], "-build");
    let found = app.call("tab.status", json!({"target": "-build"}));
    assert_eq!(found["session_id"], id);

    let refused = app.begin(
        "tab.rename",
        json!({"session_id": id, "session_name": "a\rb"}),
    );
    assert!(app.end(&refused).is_err());
    let refused = app.begin("tab.open", json!({"session_name": "a\rb"}));
    assert!(app.end(&refused).is_err());
    assert_eq!(app.ask("tab.list")["tabs"].as_array().unwrap().len(), 2);

    // The name of a reused tab changes too, and a closed one comes back with it.
    let again = app.call(
        "tab.open",
        json!({"reuse_existing": true, "session_name": "-build", "focus": false}),
    );
    assert_eq!(again["session_name"], "-build");
    app.call("tab.close", json!({"target": "-build", "force": true}));
    app.settle();
    app.ask("tab.reopen");
    app.settle();
    let status = app.call("tab.status", json!({"target": "-build"}));
    assert_eq!(status["session_name"], "-build");

    // Two with one name: nothing is typed.
    app.call(
        "tab.open",
        json!({"session_name": "-build", "focus": false}),
    );
    app.settle();
    for (method, params) in [
        (
            "tab.send",
            json!({"target": "-build", "text": "typed-by-name"}),
        ),
        (
            "msg.send",
            json!({"to": "-build", "message": "typed-by-name"}),
        ),
    ] {
        let asked = app.begin(method, params);
        let error = app.end(&asked).unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
    }
    app.settle();
    for tab in app.ask("tab.list")["tabs"].as_array().unwrap().clone() {
        let read = app.call("tab.read", json!({"session_id": tab["session_id"]}));
        assert!(!read.to_string().contains("typed-by-name"), "{read}");
    }
}

#[test]
fn every_tab_command_takes_a_name_with_a_dash_after_two_dashes() {
    let commands: [&[&str]; 11] = [
        &["focus"],
        &["status"],
        &["pin"],
        &["unpin"],
        &["close"],
        &["read"],
        &["move", "--left"],
        &["auto-nudge"],
        &["wait"],
        &["send"],
        &["rename"],
    ];
    for command in commands {
        let after: &[&str] = match command[0] {
            "auto-nudge" => &["on"],
            "send" => &["text"],
            "rename" => &["new"],
            _ => &[],
        };
        let mut argv = vec!["tab"];
        argv.extend(command);
        argv.extend(["--", "-x"]);
        argv.extend(after);
        let (_, params) = parsed(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        assert_eq!(params["target"], "-x", "{argv:?}");
    }
    let (_, params) = parsed(&["tab", "rename", "3", "--", "-x"]).unwrap();
    assert_eq!(params["session_name"], "-x");
    assert_eq!(params["session_id"], 3);
}

#[test]
fn tab_wait_takes_one_target() {
    for argv in [
        &["tab", "wait", "3", "5"][..],
        &["tab", "wait", "--", "-x", "--timeout", "5"],
    ] {
        assert!(parsed(argv).is_err(), "{argv:?}");
    }
    let (_, params) = parsed(&["tab", "wait", "--timeout", "5", "--", "-x"]).unwrap();
    assert_eq!(params["target"], "-x");
}

/// A shell at its prompt, as rush marks it.
const AT_PROMPT: &str = "stty raw -echo; \
    printf 'ready\\r\\n$ \\033]133;B\\007\\033[?2004h'; exec cat >/dev/null";

#[test]
fn start_claude_refuses_a_bad_name_and_names_a_renamed_pane() {
    const BUTTON: &str = "inspector-start-claude";
    empty_home();
    let launch = || {
        Ok(Launch {
            options: support::sh(AT_PROMPT),
            fallback: false,
        })
    };
    let mut app = App::launching("name-start", Clipboard::memory(), None, launch, |_| {});
    app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "mine"}),
    );
    app.harness.resize(1400., 800.);
    app.harness
        .runtime_mut()
        .activate("inspector-toggle-btn")
        .unwrap();
    let said = |h: &Harness| {
        let dom = h.runtime().dom();
        let node = dom.by_id(BUTTON)?;
        Some(dom.get(node).ok()?.name().to_owned())
    };
    wait(&mut app.harness, "the button", |h| {
        said(h).as_deref() == Some("Start Claude")
    });
    for (typed, allowed) in [("12", false), ("other", true)] {
        let runtime = app.harness.runtime_mut();
        runtime.activate("inspector-session-name").unwrap();
        let select = Event::Edit {
            key: EditKey::SelectAll,
            extend: false,
            by_word: false,
        };
        runtime.dispatch(select).unwrap();
        runtime.dispatch(Event::Text(typed.to_owned())).unwrap();
        app.harness.draw();
        let button = said(&app.harness).unwrap();
        assert_eq!(button == "Start Claude", allowed, "{typed}: {button}");
    }
    app.harness.runtime_mut().activate(BUTTON).unwrap();
    app.harness.draw();
    app.settle();
    assert_eq!(app.ask("tab.list")["tabs"][0]["session_name"], "other");
}

#[test]
fn a_tab_with_codex_is_renamed_and_nothing_is_typed_into_it() {
    empty_home();
    let folder = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("codex-stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let codex = folder.join("codex");
    let script = "#!/bin/sh\nstty -echo; echo ready; while read x; do echo \"read-$x\"; done\n";
    std::fs::write(&codex, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let launch = move || {
        Ok(Launch {
            options: support::sh(&format!("exec '{}'", codex.display())),
            fallback: false,
        })
    };
    let mut app = App::launching("name-codex", Clipboard::memory(), None, launch, |_| {});
    let renamed = app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "reviewer"}),
    );
    assert_eq!(renamed["session_name"], "reviewer");
    // The next line that the program reads is the first one that was sent.
    app.call("tab.send", json!({"target": "reviewer", "text": "after"}));
    wait(&mut app.harness, "the line", |h| {
        support::slow_app::grid(h, 0).contains("read-after")
    });
    let grid = support::slow_app::grid(&app.harness, 0);
    assert_eq!(grid.matches("read-").count(), 1, "{grid}");
    assert!(!grid.contains("reviewer"), "{grid}");
}

#[test]
fn a_notification_is_headed_with_the_name_and_says_which_workspace() {
    struct Spy(Mutex<Vec<Notification>>);
    impl Notifier for Spy {
        fn send(&self, notification: &Notification) {
            self.0.lock().unwrap().push(notification.clone());
        }
    }
    empty_home();
    let spy = Arc::new(Spy(Mutex::new(Vec::new())));
    let folder = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let gate = folder.join(format!("notify-{}", std::process::id()));
    let _ = std::fs::remove_file(&gate);
    let report = "printf '\\033]7501;state=blocked:app=agy:kind=permission\\033\\\\'";
    let script = format!(
        "echo ready; while [ ! -e '{}' ]; do sleep 0.02; done; {report}; read x",
        gate.display()
    );
    let next = AtomicUsize::new(0);
    let daemon = SlowDaemon::start("name-notify");
    let control = daemon.socket.with_extension("ctl");
    let (path, ctl, sink) = (daemon.socket.clone(), control.clone(), Arc::clone(&spy));
    let mut harness = Harness::open(1000., 600., move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            move || {
                let first = next.fetch_add(1, Ordering::Relaxed) == 0;
                Ok(Launch {
                    options: support::sh(if first { &script } else { "echo ready; read x" }),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            None,
            sink,
            path,
            Some(ctl),
        )
    });
    let call = |harness: &mut Harness, method: &'static str, params: Value| {
        let (send, answer) = mpsc::channel();
        let control = control.clone();
        std::thread::spawn(move || {
            let _ = send.send(rusterm::control::send_request(&control, method, params));
        });
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            harness.take_wake(Duration::from_millis(5));
            if let Ok(answer) = answer.try_recv() {
                return answer.expect(method);
            }
            assert!(Instant::now() < deadline, "no answer");
        }
    };
    wait(&mut harness, "the first tab", |h| {
        support::slow_app::grid(h, 0).contains("ready")
    });
    let twin = json!({"session_id": 0, "session_name": "twin"});
    call(&mut harness, "tab.rename", twin);
    let other = json!({"session_name": "twin"});
    call(&mut harness, "tab.open", other);
    std::fs::write(&gate, "").unwrap();
    wait(&mut harness, "the notification", |_| {
        !spy.0.lock().unwrap().is_empty()
    });
    let note = spy.0.lock().unwrap()[0].clone();
    assert!(note.title.starts_with("twin ("), "{}", note.title);
    let workspace = call(&mut harness, "workspace.list", json!({}));
    let workspace = workspace["workspaces"][0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        note.body.starts_with(&format!("{workspace} · ")),
        "{}",
        note.body
    );
}

#[test]
fn msg_send_uses_sender_tab_name_and_keeps_one_line() {
    empty_home();
    let launch = || {
        Ok(Launch {
            options: support::sh(
                "stty -echo; echo ready; while IFS= read -r x; do printf 'LINE<%s>\\n' \"$x\"; done",
            ),
            fallback: false,
        })
    };
    let mut app = App::launching("msg-sender", Clipboard::memory(), None, launch, |_| {});
    let read_tab = |app: &mut App, sid: u64| -> String {
        app.call("tab.read", json!({"session_id": sid, "lines": 200}))["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let wait_ready = |app: &mut App, sid: u64| {
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            let text = read_tab(app, sid);
            if text.contains("ready") {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for tab {sid} ready: {text}"
            );
            app.serve(Duration::from_millis(20));
        }
    };
    let wait_for_text = |app: &mut App, sid: u64, needle: &str| -> String {
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            let text = read_tab(app, sid);
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for {needle:?} on tab {sid}; got:\n{text}"
            );
            app.serve(Duration::from_millis(20));
        }
    };

    wait_ready(&mut app, 0);

    // Tab 0 is named; Tab 1 and Tab 2 are unnamed stand-in receivers.
    app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "sender-a"}),
    );
    let tab1 = app.call("tab.open", json!({"focus": false}));
    let tab2 = app.call("tab.open", json!({"focus": false}));
    let sid1 = tab1["session_id"].as_u64().unwrap();
    let sid2 = tab2["session_id"].as_u64().unwrap();
    wait_ready(&mut app, sid1);
    wait_ready(&mut app, sid2);

    // 1. Single send from named tab.
    let sent = app.call(
        "msg.send",
        json!({"to": sid1.to_string(), "from_session_id": 0, "message": "hello-one"}),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "hello-one>");
    assert!(
        out.contains("LINE<[Message from sender-a (#0)] hello-one>"),
        "{out}"
    );

    // 2. Rename sender tab and send again; history keeps the name at send time.
    app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "sender-b"}),
    );
    let sent = app.call(
        "msg.send",
        json!({"to": sid1.to_string(), "from_session_id": 0, "message": "hello-two"}),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "hello-two>");
    assert!(
        out.contains("LINE<[Message from sender-b (#0)] hello-two>"),
        "{out}"
    );

    // 3. Broadcast (@all) uses the current sender tab name and skips sender.
    let sent = app.call(
        "msg.send",
        json!({"to": "@all", "from_session_id": 0, "message": "broadcast-msg"}),
    );
    assert_eq!(sent["deliveries"].as_array().unwrap().len(), 2, "{sent}");
    let out1 = wait_for_text(&mut app, sid1, "broadcast-msg>");
    assert!(
        out1.contains("LINE<[Message from sender-b (#0)] broadcast-msg>"),
        "{out1}"
    );
    let out2 = wait_for_text(&mut app, sid2, "broadcast-msg>");
    assert!(
        out2.contains("LINE<[Message from sender-b (#0)] broadcast-msg>"),
        "{out2}"
    );
    let sender_out = read_tab(&mut app, 0);
    assert!(
        !sender_out.contains("broadcast-msg"),
        "sender tab should not receive @all: {sender_out}"
    );

    // 4. Unnamed tab keeps "rusterm".
    let sent = app.call(
        "msg.send",
        json!({"to": sid1.to_string(), "from_session_id": sid2, "message": "unnamed-msg"}),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "unnamed-msg>");
    assert!(
        out.contains(&format!(
            "LINE<[Message from rusterm (#{sid2})] unnamed-msg>"
        )),
        "{out}"
    );

    // 5. Unknown session_id keeps "rusterm".
    let sent = app.call(
        "msg.send",
        json!({"to": sid1.to_string(), "from_session_id": 9999, "message": "unknown-msg"}),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "unknown-msg>");
    assert!(
        out.contains("LINE<[Message from rusterm (#9999)] unknown-msg>"),
        "{out}"
    );

    // 6. External call (no from_session_id) keeps "rusterm" without (#id).
    let sent = app.call(
        "msg.send",
        json!({"to": sid1.to_string(), "message": "outside-msg"}),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "outside-msg>");
    assert!(
        out.contains("LINE<[Message from rusterm] outside-msg>"),
        "{out}"
    );

    // 7. Explicit from_label takes precedence over sender tab name.
    let sent = app.call(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": 0,
            "from_label": "custom-bot",
            "message": "explicit-msg"
        }),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "explicit-msg>");
    assert!(
        out.contains("LINE<[Message from custom-bot (#0)] explicit-msg>"),
        "{out}"
    );

    // 8. Line breaks and control characters in label stay on one line.
    let sent = app.call(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": 0,
            "from_label": "bot\nnext\r\x1b[31m",
            "message": "ctrl-msg"
        }),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "ctrl-msg>");
    assert!(
        out.contains("LINE<[Message from botnext[31m (#0)] ctrl-msg>"),
        "{out}"
    );

    // Control-only explicit label falls back to sender tab name.
    let sent = app.call(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": 0,
            "from_label": "\n\r\t",
            "message": "empty-ctrl"
        }),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let out = wait_for_text(&mut app, sid1, "empty-ctrl>");
    assert!(
        out.contains("LINE<[Message from sender-b (#0)] empty-ctrl>"),
        "{out}"
    );

    // Rename sender tab again after all sends to verify history keeps send-time names.
    app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "sender-c"}),
    );

    let history = app.call("msg.history", json!({"limit": 20}));
    let messages = history["messages"].as_array().unwrap();
    let find = |msg: &str| {
        messages
            .iter()
            .find(|m| m["message"] == msg)
            .unwrap_or_else(|| panic!("missing history for {msg}: {history}"))
    };
    assert_eq!(find("hello-one")["from_label"], "sender-a");
    assert_eq!(find("hello-one")["from_session_id"], 0);
    assert_eq!(find("hello-two")["from_label"], "sender-b");
    assert_eq!(find("hello-two")["from_session_id"], 0);
    let broadcasts: Vec<_> = messages
        .iter()
        .filter(|m| m["message"] == "broadcast-msg")
        .collect();
    assert_eq!(broadcasts.len(), 2, "{history}");
    for b in broadcasts {
        assert_eq!(b["from_label"], "sender-b");
        assert_eq!(b["from_session_id"], 0);
    }
    assert_eq!(find("unnamed-msg")["from_label"], "rusterm");
    assert_eq!(find("unnamed-msg")["from_session_id"], sid2);
    assert_eq!(find("unknown-msg")["from_label"], "rusterm");
    assert_eq!(find("unknown-msg")["from_session_id"], 9999);
    assert_eq!(find("outside-msg")["from_label"], "rusterm");
    assert!(find("outside-msg")["from_session_id"].is_null());
    assert_eq!(find("explicit-msg")["from_label"], "custom-bot");
    assert_eq!(find("explicit-msg")["from_session_id"], 0);
    assert_eq!(find("ctrl-msg")["from_label"], "botnext[31m");
    assert_eq!(find("empty-ctrl")["from_label"], "sender-b");
}
