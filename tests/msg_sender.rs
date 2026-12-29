//! Sender tab name in `msg.send` and `msg.history` (#490, `docs/pane-names.md`).

mod support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rusterm::Launch;
use serde_json::json;
use support::slow_app::{empty_home, App};
use surface_platform::Clipboard;

#[test]
fn msg_send_uses_sender_tab_name_and_keeps_one_line() {
    empty_home();
    let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msg-sender-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let log_for_sh = log.clone();
    let launch = move || {
        let script = format!(
            "stty -echo; echo ready; while IFS= read -r x; do printf '%s\\n' \"$x\" >> '{}'; printf 'LINE<%s>\\n' \"$x\"; done",
            log_for_sh.display()
        );
        Ok(Launch {
            options: support::sh(&script),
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
    let wait_for_log_line = |app: &mut App, marker: &str| -> String {
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            let content = std::fs::read_to_string(&log).unwrap_or_default();
            if let Some(line) = content.lines().find(|line| line.contains(marker)) {
                return line.to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for {marker:?} in {}; got:\n{content}",
                log.display()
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

    // 9. Explicit from_label longer than 128 bytes (with Traditional Chinese
    // crossing the 128-byte boundary) is preserved without truncation, while
    // still stripping unsafe control/line-break characters and outer spaces.
    let pad = "a".repeat(126);
    let raw_long_label = format!("  {pad}繁體中文\n長標籤\x1b[31m-tail  ");
    let expected_long_label = format!("{pad}繁體中文長標籤[31m-tail");
    assert!(expected_long_label.len() > 128);
    let sent = app.call(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": 0,
            "from_label": raw_long_label,
            "message": "long-label-msg"
        }),
    );
    assert_eq!(sent["deliveries"][0]["status"], "delivered", "{sent}");
    let delivered_long = wait_for_log_line(&mut app, "long-label-msg");
    assert_eq!(
        delivered_long,
        format!("[Message from {expected_long_label} (#0)] long-label-msg")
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
    assert_eq!(find("long-label-msg")["from_label"], expected_long_label);
    assert_eq!(find("long-label-msg")["from_session_id"], 0);

    let _ = std::fs::remove_file(&log);
}
