//! End-to-end synthetic acceptance test for `rusterm mcp --send-only` (#508).
//!
//! Spawns the real compiled `rusterm mcp --send-only` binary with `.alone()`
//! against an isolated `support::slow_app::App` control socket and stand-in
//! receiver tab. No real App window, real agent, or user data is touched.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rusterm::Launch;
use serde_json::{json, Value};
use support::home::Alone;
use support::slow_app::App;
use surface_platform::Clipboard;

struct SendOnlyProc {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    out_rx: mpsc::Receiver<Value>,
    reader: Option<thread::JoinHandle<()>>,
    seen: Vec<Value>,
}

impl SendOnlyProc {
    fn spawn(socket: &PathBuf, profile_id: &str, session_id: u64, workspace: &str) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
        cmd.alone()
            .env("RUSTERM_SOCKET", socket)
            .env("RUSTERM_TAB_SOCKET", socket)
            .env("RUSTERM_PROFILE_ID", profile_id)
            .env("RUSTERM_SESSION_ID", session_id.to_string())
            .env("RUSTERM_WORKSPACE", workspace)
            .args(["mcp", "--send-only"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn real rusterm mcp --send-only");
        let stdin = child.stdin.take().expect("capture stdin");
        let stdout = child.stdout.take().expect("capture stdout");
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(Ok(line)) = lines.next() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(&line) {
                    if tx.send(val).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            out_rx: rx,
            reader: Some(reader),
            seen: Vec::new(),
        }
    }

    fn send(&mut self, msg: &Value) {
        let mut line = serde_json::to_string(msg).expect("serialize JSON-RPC");
        line.push('\n');
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).expect("write JSON-RPC");
        stdin.flush().expect("flush JSON-RPC");
    }

    fn wait_id(&mut self, app: &mut App, id: u64, limit: Duration) -> Value {
        if let Some(found) = self.seen.iter().find(|v| v["id"] == id) {
            return found.clone();
        }
        let deadline = Instant::now() + limit;
        loop {
            while let Ok(val) = self.out_rx.try_recv() {
                let matched = val["id"] == id;
                self.seen.push(val.clone());
                if matched {
                    return val;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for MCP response id={id}; seen={:#?}",
                self.seen
            );
            app.serve(Duration::from_millis(20));
        }
    }

    fn finish(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for SendOnlyProc {
    fn drop(&mut self) {
        self.finish();
    }
}

#[test]
fn send_only_mcp_delivers_once_through_real_msg_send_with_live_sender_label() {
    let log = support::home::home().join(format!("agy-msg-e2e-{}.log", std::process::id()));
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
    let mut app = App::launching("agy-msg-e2e", Clipboard::memory(), None, launch, |_| {});

    let read_tab = |app: &mut App, sid: u64| -> String {
        app.call("tab.read", json!({"session_id": sid, "lines": 200}))["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let wait_ready = |app: &mut App, sid: u64| {
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            if read_tab(app, sid).contains("ready") {
                return;
            }
            assert!(Instant::now() < deadline, "tab {sid} did not become ready");
            app.serve(Duration::from_millis(20));
        }
    };
    let wait_log = |app: &mut App, marker: &str| -> String {
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            let content = std::fs::read_to_string(&log).unwrap_or_default();
            if content.contains(marker) {
                return content;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {marker:?} in log:\n{content}"
            );
            app.serve(Duration::from_millis(20));
        }
    };

    wait_ready(&mut app, 0);
    app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "agy-sender"}),
    );
    let tab1 = app.call("tab.open", json!({"focus": false}));
    let sid1 = tab1["session_id"].as_u64().unwrap();
    wait_ready(&mut app, sid1);
    app.call(
        "tab.rename",
        json!({"session_id": sid1, "session_name": "receiver-tab"}),
    );

    let sender_status = app.call("tab.status", json!({"session_id": 0}));
    let profile_id = sender_status["profile_id"]
        .as_str()
        .expect("sender profile_id")
        .to_owned();
    let workspace = sender_status["workspace"]
        .as_str()
        .expect("sender workspace")
        .to_owned();

    let mut mcp = SendOnlyProc::spawn(&app.control, &profile_id, 0, &workspace);
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-06-18" }
    }));
    let init = mcp.wait_id(&mut app, 1, support::PATIENCE);
    assert!(init["result"]["instructions"].is_string());

    // 1. Multiline message with Chinese delivered exactly once with sender name (#0).
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "rusterm_send_message",
            "arguments": {
                "to": "receiver-tab",
                "message": "第一行\n第二行 reply-once"
            }
        }
    }));
    let wait_tab_text = |app: &mut App, sid: u64, needle: &str| -> String {
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            let text = read_tab(app, sid);
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} on tab {sid}; got:\n{text}"
            );
            app.serve(Duration::from_millis(20));
        }
    };
    let r2 = mcp.wait_id(&mut app, 2, support::PATIENCE);
    assert_eq!(r2["result"]["isError"], false, "{r2:#?}");
    let content = wait_log(&mut app, "reply-once");
    assert_eq!(
        content
            .lines()
            .filter(|l| l.contains("[Message from agy-sender (#0)] 第一行"))
            .count(),
        1,
        "expected exact single header line:\n{content}"
    );
    assert_eq!(
        content
            .lines()
            .filter(|l| l.contains("第二行 reply-once"))
            .count(),
        1,
        "expected exact single second line:\n{content}"
    );
    // Per-tab screen evidence confirms target tab received it, not sender.
    let recv_out = wait_tab_text(&mut app, sid1, "LINE<第二行 reply-once>");
    assert!(
        recv_out.contains("LINE<[Message from agy-sender (#0)] 第一行>"),
        "expected sender header on receiver tab {sid1}:\n{recv_out}"
    );
    let sender_out = read_tab(&mut app, 0);
    assert!(
        !sender_out.contains("reply-once"),
        "sender tab must not receive its own message:\n{sender_out}"
    );

    // 2. Rename sender tab and verify dynamic live sender label.
    app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "agy-renamed"}),
    );
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "rusterm_send_message",
            "arguments": {
                "to": "receiver-tab",
                "message": "after-rename"
            }
        }
    }));
    let r3 = mcp.wait_id(&mut app, 3, support::PATIENCE);
    assert_eq!(r3["result"]["isError"], false, "{r3:#?}");
    let content = wait_log(&mut app, "after-rename");
    assert!(
        content.contains("[Message from agy-renamed (#0)] after-rename"),
        "expected renamed sender label:\n{content}"
    );
    let recv_out2 = wait_tab_text(
        &mut app,
        sid1,
        "LINE<[Message from agy-renamed (#0)] after-rename>",
    );
    assert!(
        recv_out2.contains("LINE<[Message from agy-renamed (#0)] after-rename>"),
        "expected renamed sender header on receiver tab {sid1}:\n{recv_out2}"
    );
    let sender_out2 = read_tab(&mut app, 0);
    assert!(
        !sender_out2.contains("after-rename"),
        "sender tab must not receive renamed message:\n{sender_out2}"
    );

    // 3. Reject broadcast (@all) and disallowed tools without delivering.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "rusterm_send_message",
            "arguments": { "to": "@all", "message": "should-not-deliver" }
        }
    }));
    let r4 = mcp.wait_id(&mut app, 4, support::PATIENCE);
    assert_eq!(r4["result"]["isError"], true, "{r4:#?}");
    assert_eq!(r4["result"]["structuredContent"]["outcome"], "not_done");

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": { "name": "rusterm_list_tabs", "arguments": {} }
    }));
    let r5 = mcp.wait_id(&mut app, 5, support::PATIENCE);
    assert_eq!(r5["error"]["code"], -32602, "{r5:#?}");

    mcp.finish();
    let final_log = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !final_log.contains("should-not-deliver"),
        "rejected @all must never reach receiver:\n{final_log}"
    );
    assert!(
        !read_tab(&mut app, sid1).contains("should-not-deliver")
            && !read_tab(&mut app, 0).contains("should-not-deliver"),
        "rejected @all must not appear on either tab"
    );
    let _ = std::fs::remove_file(&log);
}

#[test]
#[ignore = "synthetic split-pane FakeCodex stand-in"]
fn stand_in_split_codex() {
    let Ok(mode) = std::env::var("SPLIT_CODEX") else {
        return;
    };
    let mut codex = support::fake_codex::FakeCodex {
        left_pane: 28,
        ..support::fake_codex::FakeCodex::default()
    };
    match mode.as_str() {
        "empty" => {}
        "draft" => codex.key(b"keep my draft"),
        "asks" => codex.asks = true,
        other => panic!("unknown SPLIT_CODEX mode: {other}"),
    }
    let show = |text: &str| {
        let mut out = std::io::stdout();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    };
    let columns = || -> usize {
        // SAFETY: zeroed winsize filled by ioctl for our own controlling tty.
        let size = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            libc::ioctl(0, libc::TIOCGWINSZ, &mut size);
            size
        };
        usize::from(size.ws_col).max(80)
    };
    let mut bytes = [0u8; 65536];
    loop {
        codex.columns = columns();
        show(&codex.screen());
        match std::io::stdin().read(&mut bytes) {
            Ok(n @ 1..) => codex.key(&bytes[..n]),
            _ => return,
        }
    }
}

#[test]
fn send_only_mcp_delivers_to_split_pane_codex_and_protects_draft_and_question() {
    let me = std::env::current_exe().expect("current test binary");
    let launch_codex = |mode: &str| {
        let script = format!(
            "stty raw -echo; exec '{}' --exact stand_in_split_codex --ignored --nocapture",
            me.display()
        );
        let mut opts = support::sh(&script).env("SPLIT_CODEX", mode);
        opts.columns = 120;
        opts.rows = 24;
        rusterm::daemon::SpawnSessionRequest::from_options("w".into(), opts, false)
    };
    let mut app = App::with("agy-split-e2e", Clipboard::memory(), |client| {
        // Tab 0 is the isolated sender shell (shows `ready`); tabs 1..=3 are
        // the synthetic split-pane Codex receivers (matching `message_draft.rs`).
        let sender = rusterm::daemon::SpawnSessionRequest::from_options(
            "w".into(),
            support::sh(support::slow_app::ECHO),
            false,
        );
        client.spawn_session(sender).expect("spawn sender tab");
        for mode in ["empty", "draft", "asks"] {
            client.spawn_session(launch_codex(mode)).expect("spawn");
        }
    });

    let read_tab = |app: &mut App, sid: u64| -> String {
        app.call("tab.read", json!({"session_id": sid, "lines": 200}))["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let wait_tab = |app: &mut App, sid: u64, needle: &str| -> String {
        let deadline = Instant::now() + support::PATIENCE;
        loop {
            let text = read_tab(app, sid);
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} on tab {sid}; got:\n{text}"
            );
            app.serve(Duration::from_millis(20));
        }
    };

    wait_tab(&mut app, 0, "ready");
    wait_tab(&mut app, 1, "OpenAI Codex");
    wait_tab(&mut app, 2, "keep my draft");
    wait_tab(&mut app, 3, "Yes, proceed");

    for sid in [1, 2, 3] {
        let st = app.call("tab.status", json!({"session_id": sid}));
        assert_eq!(st["program"], "codex", "tab {sid} must report codex: {st}");
    }

    app.call(
        "tab.rename",
        json!({"session_id": 0, "session_name": "agy-sender"}),
    );
    app.call(
        "tab.rename",
        json!({"session_id": 1, "session_name": "codex-empty"}),
    );
    app.call(
        "tab.rename",
        json!({"session_id": 2, "session_name": "codex-draft"}),
    );
    app.call(
        "tab.rename",
        json!({"session_id": 3, "session_name": "codex-asks"}),
    );

    let sender_status = app.call("tab.status", json!({"session_id": 0}));
    let profile_id = sender_status["profile_id"]
        .as_str()
        .expect("sender profile_id")
        .to_owned();
    let workspace = sender_status["workspace"]
        .as_str()
        .expect("sender workspace")
        .to_owned();

    let mut mcp = SendOnlyProc::spawn(&app.control, &profile_id, 0, &workspace);
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-06-18" }
    }));
    let init = mcp.wait_id(&mut app, 1, support::PATIENCE);
    assert!(init["result"]["instructions"].is_string());

    // 1. Multiline Chinese message delivered exactly once to empty split-pane Codex.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "rusterm_send_message",
            "arguments": {
                "to": "codex-empty",
                "message": "第一行\n第二行 split-ok"
            }
        }
    }));
    let r2 = mcp.wait_id(&mut app, 2, support::PATIENCE);
    assert_eq!(r2["result"]["isError"], false, "{r2:#?}");
    let out1 = wait_tab(&mut app, 1, "SENT<[Message from agy-sender (#0)]");
    assert_eq!(
        out1.matches("SENT<[Message from agy-sender (#0)]").count(),
        1,
        "expected exactly one delivered message on split-pane Codex:\n{out1}"
    );
    assert!(out1.contains("split-ok"), "expected message body:\n{out1}");

    // 2. Existing draft in split-pane Codex must be preserved and never joined.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "rusterm_send_message",
            "arguments": {
                "to": "codex-draft",
                "message": "do-not-join"
            }
        }
    }));
    let r3 = mcp.wait_id(&mut app, 3, support::PATIENCE);
    assert_eq!(r3["result"]["isError"], true, "{r3:#?}");
    assert_eq!(
        r3["result"]["structuredContent"]["outcome"], "not_done",
        "{r3:#?}"
    );
    let r3_text = r3["result"]["content"][0]["text"]
        .as_str()
        .expect("draft refusal text");
    assert!(
        r3_text.to_ascii_lowercase().contains("draft"),
        "expected draft refusal reason: {r3_text:?}"
    );
    let out2 = read_tab(&mut app, 2);
    assert!(
        out2.contains("keep my draft"),
        "existing draft must remain intact:\n{out2}"
    );
    assert!(
        !out2.contains("do-not-join"),
        "refused message must not enter draft box:\n{out2}"
    );

    // 3. Permission question in split-pane Codex must not be answered or typed into.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "rusterm_send_message",
            "arguments": {
                "to": "codex-asks",
                "message": "do-not-approve"
            }
        }
    }));
    let r4 = mcp.wait_id(&mut app, 4, support::PATIENCE);
    assert_eq!(r4["result"]["isError"], true, "{r4:#?}");
    assert_eq!(
        r4["result"]["structuredContent"]["outcome"], "not_done",
        "{r4:#?}"
    );
    let r4_text = r4["result"]["content"][0]["text"]
        .as_str()
        .expect("question refusal text")
        .to_ascii_lowercase();
    assert!(
        r4_text.contains("wait") || r4_text.contains("answer") || r4_text.contains("question"),
        "expected waiting/question refusal reason: {r4_text:?}"
    );
    let out3 = read_tab(&mut app, 3);
    assert!(
        out3.contains("Yes, proceed"),
        "permission prompt must stay open:\n{out3}"
    );
    assert!(
        !out3.contains("do-not-approve"),
        "refused message must not enter question prompt:\n{out3}"
    );

    mcp.finish();
}
