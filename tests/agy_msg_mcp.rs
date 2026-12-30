#[path = "support/home.rs"]
mod home;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use serde_json::{json, Value};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET_POLL: Duration = Duration::from_millis(10);

/// Private `0o700` directory with a short path so Unix domain sockets stay well
/// within macOS `SUN_LEN`. Created atomically with `create_dir`.
struct PrivateDir {
    path: PathBuf,
}

impl PrivateDir {
    fn new(label: &str) -> Self {
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/rt508-{label}-{pid}-{seq}"));
            let created = std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(false)
                .create(&path);
            match created {
                Ok(()) => return Self { path },
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create private test dir {}: {err}", path.display()),
            }
        }
        panic!("could not allocate unique private test dir for {label}");
    }

    fn home(&self) -> PathBuf {
        let home = self.path.join("h");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(false)
            .create(&home)
            .expect("create private fake HOME");
        home
    }

    fn socket(&self) -> PathBuf {
        self.path.join("s.sock")
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

enum Reply {
    Json(Value),
    /// Close the connection without writing a response line.
    DropConnection,
}

struct RecordingSocket {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    received: Arc<Mutex<Vec<Value>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RecordingSocket {
    fn start(path: PathBuf, responder: impl Fn(&Value) -> Reply + Send + 'static) -> Self {
        let listener = UnixListener::bind(&path).expect("bind synthetic unix socket");
        listener
            .set_nonblocking(true)
            .expect("set mock listener nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let received = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&received);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                        let mut reader = BufReader::new(match stream.try_clone() {
                            Ok(cloned) => cloned,
                            Err(_) => continue,
                        });
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => continue,
                            Ok(_) => {}
                        }
                        let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                            continue;
                        };
                        recorded.lock().unwrap().push(req.clone());
                        if let Reply::Json(resp) = responder(&req) {
                            let mut encoded = serde_json::to_string(&resp).unwrap();
                            encoded.push('\n');
                            let _ = stream.write_all(encoded.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(SOCKET_POLL);
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            path,
            stop,
            received,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<Value> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
        self.received.lock().unwrap().clone()
    }
}

impl Drop for RecordingSocket {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

struct SessionOutput {
    status: ExitStatus,
    responses: Vec<Value>,
    stdout: String,
    stderr: String,
}

fn wait_bounded(child: &mut Child, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait().expect("poll child process") {
            Some(status) => return status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child process did not exit within {limit:?}");
            }
            None => thread::sleep(SOCKET_POLL),
        }
    }
}

fn run_mcp(
    args: &[&str],
    fake_home: &Path,
    envs: &[(&str, &str)],
    requests: &[Value],
) -> SessionOutput {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
    cmd.alone()
        .env("HOME", fake_home)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().expect("spawn rusterm mcp");
    let stdout = child.stdout.take().expect("capture stdout");
    let stderr = child.stderr.take().expect("capture stderr");
    let out_reader = thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(stdout);
        let _ = std::io::Read::read_to_string(&mut reader, &mut buf);
        buf
    });
    let err_reader = thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = std::io::Read::read_to_string(&mut reader, &mut buf);
        buf
    });

    if let Some(mut stdin) = child.stdin.take() {
        for req in requests {
            let mut line = serde_json::to_string(req).expect("serialize MCP request");
            line.push('\n');
            if stdin.write_all(line.as_bytes()).is_err() {
                break;
            }
        }
        let _ = stdin.flush();
    }

    let status = wait_bounded(&mut child, EXIT_TIMEOUT);
    let stdout = out_reader.join().expect("read stdout thread");
    let stderr = err_reader.join().expect("read stderr thread");
    let responses = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|err| panic!("invalid JSON-RPC response line {line:?}: {err}"))
        })
        .collect();

    SessionOutput {
        status,
        responses,
        stdout,
        stderr,
    }
}

fn init_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": { "protocolVersion": "2025-06-18" }
    })
}

fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    })
}

fn response_by_id(responses: &[Value], id: u64) -> &Value {
    responses
        .iter()
        .find(|resp| resp["id"] == id)
        .unwrap_or_else(|| panic!("missing response for id {id}: {responses:#?}"))
}

fn assert_no_fallback_command(text: &str) {
    assert!(
        !text.contains("rusterm msg send"),
        "must not emit fallback terminal command in response: {text:?}"
    );
}

fn bound_env(socket: &str) -> Vec<(&str, &str)> {
    vec![
        ("RUSTERM_SOCKET", socket),
        ("RUSTERM_TAB_SOCKET", socket),
        ("RUSTERM_PROFILE_ID", "synthetic-profile"),
        ("RUSTERM_SESSION_ID", "42"),
        ("RUSTERM_WORKSPACE", "demo"),
    ]
}

#[test]
fn send_only_initialize_and_tools_list_expose_only_send_message() {
    let dir = PrivateDir::new("surf");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({"id": req["id"], "ok": true, "result": {}}))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();
    let mut envs = bound_env(&sock_str);
    envs.push(("RUSTERM_HIVE", "1"));

    let out = run_mcp(
        &["mcp", "--send-only"],
        &fake_home,
        &envs,
        &[
            init_request(1),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ],
    );
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stderr={:?}; stdout={:?}",
        out.status,
        out.stderr,
        out.stdout
    );
    assert!(
        recorded.is_empty(),
        "discovery must not touch socket: {recorded:#?}"
    );

    let init = response_by_id(&out.responses, 1);
    let instructions = init["result"]["instructions"]
        .as_str()
        .expect("initialize instructions string");
    assert!(
        instructions.contains("rusterm_send_message"),
        "instructions should mention rusterm_send_message: {instructions:?}"
    );
    for forbidden in [
        "rusterm_list_tabs",
        "rusterm_tab_status",
        "rusterm_read_screen",
        "rusterm_send_input",
        "rusterm_open_tab",
        "rusterm_new_worktree",
        "rusterm_list_workspaces",
        "rusterm_discover_workspace",
        "rusterm_ask_user",
        "rusterm_message_history",
        "rusterm_pipeline_",
    ] {
        assert!(
            !instructions.contains(forbidden),
            "send-only instructions must not mention {forbidden}: {instructions:?}"
        );
    }

    let list = response_by_id(&out.responses, 2);
    let tools = list["result"]["tools"]
        .as_array()
        .expect("tools/list array");
    assert_eq!(tools.len(), 1, "expected only 1 tool: {tools:#?}");
    let tool = &tools[0];
    assert_eq!(tool["name"], "rusterm_send_message");

    let schema = &tool["inputSchema"];
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    let props: BTreeSet<&str> = schema["properties"]
        .as_object()
        .expect("properties object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(props, BTreeSet::from(["message", "to"]));
    let required: BTreeSet<&str> = schema["required"]
        .as_array()
        .expect("required array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(required, BTreeSet::from(["message", "to"]));
}

#[test]
fn send_only_rejects_other_tools_and_identity_spoofing_without_socket_writes() {
    let dir = PrivateDir::new("deny");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({"id": req["id"], "ok": true, "result": {}}))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();
    let mut envs = bound_env(&sock_str);
    envs.push(("RUSTERM_HIVE", "1"));

    let mut requests = vec![init_request(1)];
    let mut next_id = 2u64;

    for tool_name in [
        "rusterm_ask_user",
        "rusterm_list_tabs",
        "rusterm_tab_status",
        "rusterm_read_screen",
        "rusterm_send_input",
        "rusterm_open_tab",
        "rusterm_close_tab",
        "rusterm_focus_tab",
        "rusterm_message_history",
        "rusterm_new_worktree",
        "rusterm_list_workspaces",
        "rusterm_discover_workspace",
        "rusterm_pipeline_list",
        "rusterm_pipeline_submit",
        "rusterm_pipeline_status",
        "rusterm_unknown_tool",
        "nonexistent",
    ] {
        requests.push(tool_call(next_id, tool_name, json!({})));
        next_id += 1;
    }
    let tool_reject_end = next_id;

    for bad_args in [
        json!({"to": "peer", "message": "hi", "from_session_id": 99}),
        json!({"to": "peer", "message": "hi", "from_label": "spoofed"}),
        json!({"to": "peer", "message": "hi", "caller_workspace": "other"}),
        json!({"to": "peer", "message": "hi", "_caller": {"session_id": 99, "profile_id": "x"}}),
        json!({"to": "peer", "message": "hi", "extra": true}),
        json!({"to": "peer"}),
        json!({"message": "hi"}),
        json!({"to": 123, "message": "hi"}),
        json!({"to": "peer", "message": 456}),
    ] {
        requests.push(tool_call(next_id, "rusterm_send_message", bad_args));
        next_id += 1;
    }

    let out = run_mcp(&["mcp", "--send-only"], &fake_home, &envs, &requests);
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stderr={:?}",
        out.status,
        out.stderr
    );
    assert!(
        recorded.is_empty(),
        "rejected calls must never write to socket: {recorded:#?}"
    );

    for id in 2..tool_reject_end {
        let resp = response_by_id(&out.responses, id);
        assert_eq!(
            resp["error"]["code"], -32602,
            "expected -32602 for disallowed tool id={id}: {resp:#?}"
        );
    }
    for id in tool_reject_end..next_id {
        let resp = response_by_id(&out.responses, id);
        let rejected = resp.get("error").is_some() || resp["result"]["isError"] == true;
        assert!(
            rejected,
            "expected rejection for invalid/spoofed send args id={id}: {resp:#?}"
        );
    }
}

#[test]
fn send_only_delivers_once_with_server_owned_caller_and_preserved_message() {
    let dir = PrivateDir::new("ok");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({
            "id": req["id"],
            "ok": true,
            "result": {
                "deliveries": [
                    {
                        "id": 7,
                        "session_id": 7,
                        "workspace": "demo",
                        "status": "delivered"
                    }
                ]
            }
        }))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();
    let message = "line 1\nline 2 — 中文回覆\n- flag-like\n\\trailing\\";

    let out = run_mcp(
        &["mcp", "--send-only"],
        &fake_home,
        &bound_env(&sock_str),
        &[
            init_request(1),
            tool_call(
                2,
                "rusterm_send_message",
                json!({ "to": "unique-tab", "message": message }),
            ),
        ],
    );
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stderr={:?}",
        out.status,
        out.stderr
    );
    assert_eq!(recorded.len(), 1, "expected exactly 1 RPC: {recorded:#?}");
    let rpc = &recorded[0];
    assert_eq!(rpc["method"], "msg.send");
    assert_eq!(rpc["params"]["to"], "unique-tab");
    assert_eq!(rpc["params"]["message"], message);
    assert_eq!(
        rpc["params"]["_caller"],
        json!({"session_id": 42, "profile_id": "synthetic-profile"})
    );

    let resp = response_by_id(&out.responses, 2);
    assert_eq!(resp["result"]["isError"], false, "{resp:#?}");
}

#[test]
fn send_only_fails_closed_without_valid_tab_owner_identity() {
    let dir = PrivateDir::new("auth");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({"id": req["id"], "ok": true, "result": {}}))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();
    let other_sock = dir.path.join("other.sock");
    let other_str = other_sock.to_str().unwrap().to_owned();

    let cases: &[(&str, Vec<(&str, &str)>)] = &[
        (
            "missing session id",
            vec![
                ("RUSTERM_SOCKET", &sock_str),
                ("RUSTERM_TAB_SOCKET", &sock_str),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
            ],
        ),
        (
            "missing profile id",
            vec![
                ("RUSTERM_SOCKET", &sock_str),
                ("RUSTERM_TAB_SOCKET", &sock_str),
                ("RUSTERM_SESSION_ID", "42"),
            ],
        ),
        (
            "mismatched tab socket",
            vec![
                ("RUSTERM_SOCKET", &sock_str),
                ("RUSTERM_TAB_SOCKET", &other_str),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
                ("RUSTERM_SESSION_ID", "42"),
            ],
        ),
        (
            "non-numeric session id",
            vec![
                ("RUSTERM_SOCKET", &sock_str),
                ("RUSTERM_TAB_SOCKET", &sock_str),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
                ("RUSTERM_SESSION_ID", "not-a-number"),
            ],
        ),
    ];

    for (label, envs) in cases {
        let out = run_mcp(
            &["mcp", "--send-only"],
            &fake_home,
            envs,
            &[
                init_request(1),
                tool_call(
                    2,
                    "rusterm_send_message",
                    json!({ "to": "unique-tab", "message": "hello" }),
                ),
            ],
        );
        assert!(
            out.status.success(),
            "{label}: expected exit 0, got {:?}; stderr={:?}",
            out.status,
            out.stderr
        );
        let resp = response_by_id(&out.responses, 2);
        assert_eq!(resp["result"]["isError"], true, "{label}: {resp:#?}");
        assert_eq!(
            resp["result"]["structuredContent"]["outcome"], "not_done",
            "{label}: {resp:#?}"
        );
        if let Some(text) = resp["result"]["content"][0]["text"].as_str() {
            assert_no_fallback_command(text);
        }
    }

    let recorded = sock.finish();
    assert!(
        recorded.is_empty(),
        "unowned caller must never write to socket: {recorded:#?}"
    );
}

#[test]
fn send_only_does_not_resend_on_dropped_reply_or_partial_failure() {
    // 1. Dropped reply -> unknown, exactly 1 request, no fallback command.
    let dir_drop = PrivateDir::new("drop");
    let sock_drop = RecordingSocket::start(dir_drop.socket(), |_| Reply::DropConnection);
    let sock_drop_str = sock_drop.path.to_str().unwrap().to_owned();
    let out_drop = run_mcp(
        &["mcp", "--send-only"],
        &dir_drop.home(),
        &bound_env(&sock_drop_str),
        &[
            init_request(1),
            tool_call(
                2,
                "rusterm_send_message",
                json!({ "to": "unique-tab", "message": "once only" }),
            ),
        ],
    );
    let recorded_drop = sock_drop.finish();
    assert!(
        out_drop.status.success(),
        "expected exit 0, got {:?}; stderr={:?}",
        out_drop.status,
        out_drop.stderr
    );
    assert_eq!(
        recorded_drop.len(),
        1,
        "dropped reply must not auto-resend: {recorded_drop:#?}"
    );
    let drop_resp = response_by_id(&out_drop.responses, 2);
    assert_eq!(drop_resp["result"]["isError"], true, "{drop_resp:#?}");
    assert_eq!(
        drop_resp["result"]["structuredContent"]["outcome"], "unknown",
        "{drop_resp:#?}"
    );
    if let Some(text) = drop_resp["result"]["content"][0]["text"].as_str() {
        assert_no_fallback_command(text);
    }

    // 2. Partial/failed delivery -> exactly 1 request, reason preserved, no fallback command.
    let dir_fail = PrivateDir::new("pfail");
    let sock_fail = RecordingSocket::start(dir_fail.socket(), |req| {
        Reply::Json(json!({
            "id": req["id"],
            "ok": true,
            "result": {
                "deliveries": [
                    {
                        "id": 9,
                        "session_id": 9,
                        "workspace": "demo",
                        "status": "failed",
                        "reason": "target tab has a draft"
                    }
                ]
            }
        }))
    });
    let sock_fail_str = sock_fail.path.to_str().unwrap().to_owned();
    let out_fail = run_mcp(
        &["mcp", "--send-only"],
        &dir_fail.home(),
        &bound_env(&sock_fail_str),
        &[
            init_request(1),
            tool_call(
                2,
                "rusterm_send_message",
                json!({ "to": "unique-tab", "message": "once only" }),
            ),
        ],
    );
    let recorded_fail = sock_fail.finish();
    assert!(
        out_fail.status.success(),
        "expected exit 0, got {:?}; stderr={:?}",
        out_fail.status,
        out_fail.stderr
    );
    assert_eq!(
        recorded_fail.len(),
        1,
        "partial failure must not auto-resend: {recorded_fail:#?}"
    );
    let fail_resp = response_by_id(&out_fail.responses, 2);
    let fail_text = fail_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("failure response text");
    assert!(
        fail_text.contains("failed") && fail_text.contains("target tab has a draft"),
        "expected failure reason in output: {fail_text:?}"
    );
    assert_no_fallback_command(fail_text);
}

#[test]
fn general_mcp_keeps_existing_surface_and_rejects_unknown_flags() {
    let dir = PrivateDir::new("gen");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({"id": req["id"], "ok": true, "result": {}}))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();

    let out = run_mcp(
        &["mcp"],
        &fake_home,
        &bound_env(&sock_str),
        &[
            init_request(1),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ],
    );
    let recorded = sock.finish();
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert!(recorded.is_empty());

    let list = response_by_id(&out.responses, 2);
    let names: BTreeSet<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "rusterm_list_tabs",
        "rusterm_open_tab",
        "rusterm_send_message",
        "rusterm_read_screen",
    ] {
        assert!(
            names.contains(expected),
            "general mcp missing {expected}: {names:?}"
        );
    }

    let bad = run_mcp(&["mcp", "--unknown-flag"], &fake_home, &[], &[]);
    assert_eq!(bad.status.code(), Some(2), "stderr={:?}", bad.stderr);
    assert!(bad.stdout.is_empty(), "stdout={:?}", bad.stdout);
    assert!(bad.stderr.contains("error:"), "stderr={:?}", bad.stderr);
}

#[test]
fn send_only_derives_verified_from_session_id_and_workspace_scope() {
    let dir = PrivateDir::new("sid");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({
            "id": req["id"],
            "ok": true,
            "result": {
                "deliveries": [
                    {
                        "id": 7,
                        "session_id": 7,
                        "workspace": "demo",
                        "status": "delivered"
                    }
                ]
            }
        }))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();

    let out = run_mcp(
        &["mcp", "--send-only"],
        &fake_home,
        &bound_env(&sock_str),
        &[
            init_request(1),
            tool_call(
                2,
                "rusterm_send_message",
                json!({ "to": "unique-tab", "message": "reply" }),
            ),
        ],
    );
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stderr={:?}",
        out.status,
        out.stderr
    );
    assert_eq!(recorded.len(), 1, "expected exactly 1 RPC: {recorded:#?}");
    let params = &recorded[0]["params"];
    assert_eq!(
        params["_caller"],
        json!({"session_id": 42, "profile_id": "synthetic-profile"})
    );
    // `rpc_msg_send` derives `[Message from <tab> (#id)]` from `from_session_id`,
    // never from `_caller` alone. `from_label` must stay unset so tab renames
    // remain accurate.
    assert_eq!(
        params["from_session_id"], 42,
        "missing derived from_session_id: {params:#?}"
    );
    assert_eq!(
        params["caller_workspace"], "demo",
        "missing derived caller_workspace: {params:#?}"
    );
    assert!(
        params.get("from_label").is_none(),
        "must not hardcode from_label: {params:#?}"
    );
}

#[test]
fn send_only_rejects_broadcast_blank_and_multiline_targets_without_socket_writes() {
    let dir = PrivateDir::new("bcast");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({"id": req["id"], "ok": true, "result": {}}))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();

    let bad_targets = ["@all", " @all ", "@ALL", "", "   ", "\t\n", "tab-a\ntab-b"];
    let mut requests = vec![init_request(1)];
    for (idx, target) in bad_targets.iter().enumerate() {
        requests.push(tool_call(
            (idx + 2) as u64,
            "rusterm_send_message",
            json!({ "to": target, "message": "hello" }),
        ));
    }

    let out = run_mcp(
        &["mcp", "--send-only"],
        &fake_home,
        &bound_env(&sock_str),
        &requests,
    );
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stderr={:?}",
        out.status,
        out.stderr
    );
    assert!(
        recorded.is_empty(),
        "broadcast/blank targets must never write to socket: {recorded:#?}"
    );

    for (idx, target) in bad_targets.iter().enumerate() {
        let resp = response_by_id(&out.responses, (idx + 2) as u64);
        assert_eq!(
            resp["result"]["isError"], true,
            "target {target:?} must be refused: {resp:#?}"
        );
        assert_eq!(
            resp["result"]["structuredContent"]["outcome"], "not_done",
            "target {target:?} must report not_done: {resp:#?}"
        );
        if let Some(text) = resp["result"]["content"][0]["text"].as_str() {
            assert_no_fallback_command(text);
        }
    }
}

#[test]
fn send_only_ignores_tools_call_notification_without_id() {
    let dir = PrivateDir::new("notif");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({"id": req["id"], "ok": true, "result": {}}))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();

    let out = run_mcp(
        &["mcp", "--send-only"],
        &fake_home,
        &bound_env(&sock_str),
        &[
            init_request(1),
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {
                    "name": "rusterm_send_message",
                    "arguments": { "to": "unique-tab", "message": "should not send" }
                }
            }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        ],
    );
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stderr={:?}",
        out.status,
        out.stderr
    );
    assert!(
        recorded.is_empty(),
        "tools/call notification without id must never write to socket: {recorded:#?}"
    );
    assert_eq!(
        out.responses.len(),
        2,
        "only initialize and ping should receive responses: {:#?}",
        out.responses
    );
    assert!(response_by_id(&out.responses, 2)["result"].is_object());
}
