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

struct InteractiveMcp {
    child: Option<Child>,
    stdin: Option<std::process::ChildStdin>,
    out_reader: Option<thread::JoinHandle<()>>,
    responses_rx: std::sync::mpsc::Receiver<Value>,
    seen: Vec<Value>,
}

impl InteractiveMcp {
    fn spawn(args: &[&str], fake_home: &Path, envs: &[(&str, &str)]) -> Self {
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
        let mut child = cmd.spawn().expect("spawn interactive rusterm mcp");
        let stdin = child.stdin.take().expect("take stdin");
        let stdout = child.stdout.take().expect("take stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        let out_reader = thread::spawn(move || {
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
            out_reader: Some(out_reader),
            responses_rx: rx,
            seen: Vec::new(),
        }
    }

    fn send(&mut self, msg: &Value) -> bool {
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        let Ok(mut line) = serde_json::to_string(msg) else {
            return false;
        };
        line.push('\n');
        stdin.write_all(line.as_bytes()).is_ok() && stdin.flush().is_ok()
    }

    fn drain_available(&mut self) {
        while let Ok(val) = self.responses_rx.try_recv() {
            self.seen.push(val);
        }
    }

    fn recv_response_id(&mut self, id: u64, limit: Duration) -> Option<Value> {
        self.drain_available();
        if let Some(found) = self.seen.iter().find(|v| v["id"] == id) {
            return Some(found.clone());
        }
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match self.responses_rx.recv_timeout(left) {
                Ok(val) => {
                    let matched = val["id"] == id;
                    self.seen.push(val.clone());
                    if matched {
                        return Some(val);
                    }
                }
                Err(_) => return None,
            }
        }
    }

    fn finish(&mut self) -> (Option<ExitStatus>, Vec<Value>) {
        // Close stdin first, then wait bounded; kill only our own child if needed.
        drop(self.stdin.take());
        let status = self.stop_child();
        if let Some(reader) = self.out_reader.take() {
            let _ = reader.join();
        }
        self.drain_available();
        (status, std::mem::take(&mut self.seen))
    }

    fn stop_child(&mut self) -> Option<ExitStatus> {
        let mut child = self.child.take()?;
        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    return child.wait().ok();
                }
                Ok(None) => thread::sleep(SOCKET_POLL),
                Err(_) => {
                    let _ = child.kill();
                    return child.wait().ok();
                }
            }
        }
    }
}

impl Drop for InteractiveMcp {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.stop_child();
        if let Some(reader) = self.out_reader.take() {
            let _ = reader.join();
        }
    }
}

struct CancelPeer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CancelPeer {
    fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for CancelPeer {
    fn drop(&mut self) {
        self.finish();
    }
}

#[test]
fn send_only_cancels_matching_inflight_request_and_keeps_ping_responsive() {
    let dir = PrivateDir::new("cancel");
    let fake_home = dir.home();
    let sock_path = dir.socket();
    let sock_str = sock_path.to_str().unwrap().to_owned();

    let (got_req_tx, got_req_rx) = std::sync::mpsc::channel::<Value>();
    let (peer_eof_tx, peer_eof_rx) = std::sync::mpsc::channel::<Duration>();
    let req_count = Arc::new(AtomicU64::new(0));
    let req_count_peer = Arc::clone(&req_count);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_peer = Arc::clone(&stop);

    let listener = UnixListener::bind(&sock_path).expect("bind cancel socket");
    listener.set_nonblocking(true).expect("set nonblocking");
    let peer_handle = thread::spawn(move || {
        while !stop_peer.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    let read_deadline = Instant::now() + Duration::from_secs(4);
                    let got_line = loop {
                        if stop_peer.load(Ordering::Relaxed) || Instant::now() >= read_deadline {
                            break false;
                        }
                        match reader.read_line(&mut line) {
                            Ok(0) => break false,
                            Ok(_) => break true,
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    ErrorKind::WouldBlock | ErrorKind::TimedOut
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => break false,
                        }
                    };
                    if !got_line {
                        continue;
                    }
                    let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    req_count_peer.fetch_add(1, Ordering::Relaxed);
                    let _ = got_req_tx.send(req);

                    // Hold the connection open with no reply until the client
                    // cancels (closes its socket), stop is signaled, or timeout.
                    let wait_start = Instant::now();
                    let mut sink = [0u8; 16];
                    loop {
                        if stop_peer.load(Ordering::Relaxed)
                            || wait_start.elapsed() >= Duration::from_secs(4)
                        {
                            break;
                        }
                        match std::io::Read::read(&mut reader, &mut sink) {
                            Ok(0) => {
                                let _ = peer_eof_tx.send(wait_start.elapsed());
                                break;
                            }
                            Ok(_) => {}
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    ErrorKind::WouldBlock | ErrorKind::TimedOut
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(SOCKET_POLL);
                }
                Err(_) => break,
            }
        }
    });
    let mut peer = CancelPeer {
        path: sock_path,
        stop,
        handle: Some(peer_handle),
    };

    let mut mcp = InteractiveMcp::spawn(&["mcp", "--send-only"], &fake_home, &bound_env(&sock_str));

    let init_sent = mcp.send(&init_request(1));
    let init_resp = mcp.recv_response_id(1, Duration::from_secs(2));
    let call_sent = mcp.send(&tool_call(
        10,
        "rusterm_send_message",
        json!({ "to": "unique-tab", "message": "hold without reply" }),
    ));
    let received = got_req_rx.recv_timeout(Duration::from_secs(3)).ok();

    // Wrong-id cancel, then live ping as the synchronization point while id 10
    // is still held open on the UDS peer.
    let _ = mcp.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 999 }
    }));
    let _ = mcp.send(&json!({ "jsonrpc": "2.0", "id": 11, "method": "ping" }));
    let ping_live = mcp.recv_response_id(11, Duration::from_secs(2));
    let early_eof = peer_eof_rx.try_recv();

    // Now send matching cancel and measure peer EOF before tearing down.
    let cancel_sent = Instant::now();
    let _ = mcp.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 10 }
    }));
    let closed_after = peer_eof_rx.recv_timeout(Duration::from_secs(2)).ok();
    let cancel_elapsed = cancel_sent.elapsed();

    // Complete bounded cleanup before asserting so RED failures never leak.
    let (status, responses) = mcp.finish();
    peer.finish();

    let seen_ids: Vec<&Value> = responses.iter().map(|r| &r["id"]).collect();
    assert!(
        init_sent && init_resp.is_some(),
        "initialize failed: init_sent={init_sent} init_resp_some={} status={status:?} seen_ids={seen_ids:?} received_req={} ping_live_some={}",
        init_resp.is_some(),
        received.is_some(),
        ping_live.is_some()
    );
    assert!(call_sent, "failed to send tools/call id 10");
    let received = received.expect("fake peer must receive in-flight msg.send");
    assert_eq!(received["method"], "msg.send");
    assert_eq!(received["params"]["from_session_id"], 42);
    let ping = ping_live.expect("ping id 11 must respond while request 10 is still held open");
    assert!(
        ping["result"].is_object(),
        "ping must stay responsive: {ping:#?}"
    );
    assert!(
        matches!(early_eof, Err(std::sync::mpsc::TryRecvError::Empty)),
        "cancelling wrong requestId must not close in-flight request 10: {early_eof:?}"
    );
    let closed_after = closed_after.expect(
        "matching notifications/cancelled must close corresponding UDS connection promptly",
    );
    assert!(
        cancel_elapsed < Duration::from_secs(2),
        "cancellation took too long: {closed_after:?}"
    );
    assert!(
        status.is_some_and(|s| s.success()),
        "expected clean EOF exit, got {status:?}"
    );
    assert_eq!(
        req_count.load(Ordering::Relaxed),
        1,
        "cancelled request must never resend"
    );
    // Request 10 must not claim success or definite non-delivery once written.
    if let Some(resp10) = responses.iter().find(|r| r["id"] == 10) {
        assert_eq!(resp10["result"]["isError"], true, "{resp10:#?}");
        assert_eq!(
            resp10["result"]["structuredContent"]["outcome"], "unknown",
            "in-flight cancel after write must report unknown: {resp10:#?}"
        );
        if let Some(text) = resp10["result"]["content"][0]["text"].as_str() {
            assert_no_fallback_command(text);
        }
    }
    // No response for notification (id == null).
    assert!(
        responses.iter().all(|r| !r["id"].is_null()),
        "notifications/cancelled must not emit a response: {responses:#?}"
    );
}

#[test]
fn send_only_eof_finishes_accepted_request_despite_ask_and_cancel_noise() {
    let dir = PrivateDir::new("eof");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        thread::sleep(Duration::from_millis(50));
        Reply::Json(json!({
            "id": req["id"],
            "ok": true,
            "result": {
                "deliveries": [
                    { "id": 7, "session_id": 7, "workspace": "demo", "status": "delivered" }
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
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {}
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {
                    "name": "rusterm_send_message",
                    "arguments": { "to": "unique-tab", "message": "notification ignored" }
                }
            }),
            tool_call(3, "rusterm_ask_user", json!({ "questions": [] })),
            tool_call(
                2,
                "rusterm_send_message",
                json!({ "to": "unique-tab", "message": "clean single" }),
            ),
        ],
    );
    let recorded = sock.finish();

    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(recorded.len(), 1, "expected exactly 1 RPC: {recorded:#?}");
    assert_eq!(recorded[0]["params"]["message"], "clean single");
    assert_eq!(response_by_id(&out.responses, 3)["error"]["code"], -32602);
    assert_eq!(
        response_by_id(&out.responses, 2)["result"]["isError"],
        false
    );
}

#[test]
fn send_only_reuses_id_after_refusal_without_mixing_responses() {
    let dir = PrivateDir::new("reuse");
    let fake_home = dir.home();
    let count = Arc::new(AtomicU64::new(0));
    let count_srv = Arc::clone(&count);
    let sock = RecordingSocket::start(dir.socket(), move |req| {
        let n = count_srv.fetch_add(1, Ordering::Relaxed);
        if n == 0 {
            Reply::Json(json!({
                "id": req["id"],
                "ok": false,
                "outcome": "not_done",
                "error": "target tab not found"
            }))
        } else {
            Reply::Json(json!({
                "id": req["id"],
                "ok": true,
                "result": {
                    "deliveries": [
                        { "id": 7, "session_id": 7, "workspace": "demo", "status": "delivered" }
                    ]
                }
            }))
        }
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();

    let mut mcp = InteractiveMcp::spawn(&["mcp", "--send-only"], &fake_home, &bound_env(&sock_str));
    let _ = mcp.send(&init_request(1));
    let _ = mcp.recv_response_id(1, Duration::from_secs(2));
    let _ = mcp.send(&tool_call(
        2,
        "rusterm_send_message",
        json!({ "to": "missing-tab", "message": "first" }),
    ));
    let first = mcp.recv_response_id(2, Duration::from_secs(2));
    let _ = mcp.send(&tool_call(
        2,
        "rusterm_send_message",
        json!({ "to": "unique-tab", "message": "second" }),
    ));
    let (status, responses) = mcp.finish();
    let recorded = sock.finish();

    assert!(
        status.is_some_and(|s| s.success()),
        "expected clean EOF exit, got {status:?}"
    );
    assert!(first.is_some(), "first id 2 must finish before reuse");
    assert_eq!(recorded.len(), 2, "each client call forwards once");
    let id2: Vec<&Value> = responses.iter().filter(|r| r["id"] == 2).collect();
    assert_eq!(id2.len(), 2, "expected 2 ordered responses for reused id");
    assert_eq!(id2[0]["result"]["isError"], true);
    assert_eq!(id2[0]["result"]["structuredContent"]["outcome"], "not_done");
    assert_eq!(id2[1]["result"]["isError"], false);
}

fn check_legacy_outcome_case(
    label: &str,
    outcome_field: Option<&str>,
    error_text: &str,
    expected_outcome: &str,
) {
    let dir = PrivateDir::new("leg");
    let fake_home = dir.home();
    let error_owned = error_text.to_owned();
    let outcome_owned = outcome_field.map(str::to_owned);
    let sock = RecordingSocket::start(dir.socket(), move |req| {
        let mut body = json!({
            "id": req["id"],
            "ok": false,
            "error": error_owned,
        });
        if let Some(outcome) = &outcome_owned {
            body["outcome"] = json!(outcome);
        }
        Reply::Json(body)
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
                json!({ "to": "unique-tab", "message": "check outcome" }),
            ),
        ],
    );
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "{label}: expected exit 0, got {:?}; stderr={:?}",
        out.status,
        out.stderr
    );
    assert_eq!(recorded.len(), 1, "{label}: must not resend: {recorded:#?}");
    let resp = response_by_id(&out.responses, 2);
    assert_eq!(resp["result"]["isError"], true, "{label}: {resp:#?}");
    assert_eq!(
        resp["result"]["structuredContent"]["outcome"], expected_outcome,
        "{label}: {resp:#?}"
    );
    if let Some(text) = resp["result"]["content"][0]["text"].as_str() {
        assert_no_fallback_command(text);
    }
}

#[test]
fn send_only_legacy_may_have_been_sent_is_unknown() {
    check_legacy_outcome_case(
        "legacy may have been sent",
        None,
        "message may have been sent",
        "unknown",
    );
}

#[test]
fn send_only_legacy_write_failure_is_unknown() {
    check_legacy_outcome_case(
        "legacy write failure",
        None,
        "failed to write to terminal: broken pipe",
        "unknown",
    );
}

#[test]
fn send_only_explicit_and_legacy_not_done_controls() {
    check_legacy_outcome_case(
        "legacy definite not done",
        None,
        "session 9 not found",
        "not_done",
    );
    check_legacy_outcome_case(
        "explicit not done",
        Some("not_done"),
        "target busy",
        "not_done",
    );
    check_legacy_outcome_case(
        "explicit unknown",
        Some("unknown"),
        "timed out waiting for window",
        "unknown",
    );
}

#[test]
fn send_only_caps_unbounded_reply_line_and_accepts_fragmented_valid_reply() {
    // 1. Positive control: valid short reply sent in multiple fragments.
    {
        let dir = PrivateDir::new("frag");
        let fake_home = dir.home();
        let sock_path = dir.socket();
        let sock_str = sock_path.to_str().unwrap().to_owned();
        let req_count = Arc::new(AtomicU64::new(0));
        let req_count_peer = Arc::clone(&req_count);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_peer = Arc::clone(&stop);

        let listener = UnixListener::bind(&sock_path).expect("bind frag socket");
        listener.set_nonblocking(true).expect("set nonblocking");
        let handle = thread::spawn(move || {
            while !stop_peer.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        req_count_peer.fetch_add(1, Ordering::Relaxed);
                        let parts = [
                            r#"{"id":1,"ok":true,"#,
                            r#""result":{"deliveries":["#,
                            r#"{"id":7,"status":"delivered"}]}}"#,
                            "\n",
                        ];
                        for part in parts {
                            if stream.write_all(part.as_bytes()).is_err() {
                                break;
                            }
                            let _ = stream.flush();
                            thread::sleep(Duration::from_millis(15));
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(SOCKET_POLL);
                    }
                    Err(_) => break,
                }
            }
        });
        let mut peer = CancelPeer {
            path: sock_path,
            stop,
            handle: Some(handle),
        };

        let mut mcp =
            InteractiveMcp::spawn(&["mcp", "--send-only"], &fake_home, &bound_env(&sock_str));
        let _ = mcp.send(&init_request(1));
        let _ = mcp.recv_response_id(1, Duration::from_secs(2));
        let _ = mcp.send(&tool_call(
            2,
            "rusterm_send_message",
            json!({ "to": "unique-tab", "message": "fragmented ok" }),
        ));
        let resp = mcp.recv_response_id(2, Duration::from_secs(2));
        let (status, _) = mcp.finish();
        peer.finish();

        assert!(status.is_some_and(|s| s.success()), "status={status:?}");
        assert_eq!(req_count.load(Ordering::Relaxed), 1);
        assert_eq!(resp.expect("fragmented reply")["result"]["isError"], false);
    }

    // 2. RED: peer writes exactly 1 MiB + 1 bytes without a newline, then holds
    // the socket open. Client must disconnect at the standard 1 MiB line limit
    // and report unknown.
    const STANDARD_MAX_LINE: usize = 1024 * 1024;
    const SEND_TOTAL: usize = STANDARD_MAX_LINE + 1;
    let dir = PrivateDir::new("huge");
    let fake_home = dir.home();
    let sock_path = dir.socket();
    let sock_str = sock_path.to_str().unwrap().to_owned();
    let req_count = Arc::new(AtomicU64::new(0));
    let req_count_peer = Arc::clone(&req_count);
    let bytes_written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bytes_written_peer = Arc::clone(&bytes_written);
    let peer_finished_write = Arc::new(AtomicBool::new(false));
    let peer_finished_write_peer = Arc::clone(&peer_finished_write);
    let client_closed = Arc::new(AtomicBool::new(false));
    let client_closed_peer = Arc::clone(&client_closed);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_peer = Arc::clone(&stop);

    let listener = UnixListener::bind(&sock_path).expect("bind huge socket");
    listener.set_nonblocking(true).expect("set nonblocking");
    let handle = thread::spawn(move || {
        let chunk = vec![b'x'; 16 * 1024];
        while !stop_peer.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    req_count_peer.fetch_add(1, Ordering::Relaxed);

                    let mut written = 0usize;
                    let mut closed = false;
                    let write_deadline = Instant::now() + Duration::from_secs(2);
                    while written < SEND_TOTAL
                        && !stop_peer.load(Ordering::Relaxed)
                        && Instant::now() < write_deadline
                    {
                        let n = chunk.len().min(SEND_TOTAL - written);
                        match stream.write(&chunk[..n]) {
                            Ok(0) => {
                                closed = true;
                                break;
                            }
                            Ok(more) => {
                                written += more;
                                bytes_written_peer.store(written, Ordering::Relaxed);
                            }
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    ErrorKind::BrokenPipe
                                        | ErrorKind::ConnectionReset
                                        | ErrorKind::ConnectionAborted
                                ) =>
                            {
                                closed = true;
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if written == SEND_TOTAL {
                        peer_finished_write_peer.store(true, Ordering::Relaxed);
                    }
                    if !closed {
                        // Hold briefly so a client without a line limit fails instead
                        // of accidentally returning `unknown` due to peer EOF.
                        let hold_start = Instant::now();
                        let mut sink = [0u8; 16];
                        while !stop_peer.load(Ordering::Relaxed)
                            && hold_start.elapsed() < Duration::from_secs(2)
                        {
                            match std::io::Read::read(&mut reader, &mut sink) {
                                Ok(0) => {
                                    closed = true;
                                    break;
                                }
                                Ok(_) => {}
                                Err(err)
                                    if matches!(
                                        err.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    ) =>
                                {
                                    continue;
                                }
                                Err(_) => {
                                    closed = true;
                                    break;
                                }
                            }
                        }
                    }
                    if closed {
                        client_closed_peer.store(true, Ordering::Relaxed);
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(SOCKET_POLL);
                }
                Err(_) => break,
            }
        }
    });
    let mut peer = CancelPeer {
        path: sock_path,
        stop,
        handle: Some(handle),
    };

    let mut mcp = InteractiveMcp::spawn(&["mcp", "--send-only"], &fake_home, &bound_env(&sock_str));
    let _ = mcp.send(&init_request(1));
    let _ = mcp.recv_response_id(1, Duration::from_secs(2));
    let _ = mcp.send(&tool_call(
        2,
        "rusterm_send_message",
        json!({ "to": "unique-tab", "message": "huge reply" }),
    ));
    let resp = mcp.recv_response_id(2, Duration::from_secs(3));
    let (status, _) = mcp.finish();
    peer.finish();

    let written = bytes_written.load(Ordering::Relaxed);
    let finished_write = peer_finished_write.load(Ordering::Relaxed);
    assert!(
        finished_write || written >= STANDARD_MAX_LINE,
        "peer did not reach 1 MiB limit before stop (written={written}, finished_write={finished_write})"
    );
    assert!(
        client_closed.load(Ordering::Relaxed),
        "client must close connection when reply exceeds 1 MiB without newline (written={written}, finished_write={finished_write})"
    );
    let resp = resp.expect("client must return unknown promptly on oversized reply");
    assert_eq!(resp["result"]["isError"], true, "{resp:#?}");
    assert_eq!(
        resp["result"]["structuredContent"]["outcome"], "unknown",
        "{resp:#?}"
    );
    if let Some(text) = resp["result"]["content"][0]["text"].as_str() {
        assert_no_fallback_command(text);
    }
    assert_eq!(req_count.load(Ordering::Relaxed), 1, "must not resend");
    assert!(status.is_some_and(|s| s.success()), "status={status:?}");
}

fn check_single_delivery_reply(
    label: &str,
    reply_json: Value,
    expected_outcome: &str,
    expected_text_substr: Option<&str>,
) {
    let dir = PrivateDir::new("deliv");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), move |_| Reply::Json(reply_json.clone()));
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
                json!({ "to": "unique-tab", "message": "check delivery" }),
            ),
        ],
    );
    let recorded = sock.finish();

    assert!(
        out.status.success(),
        "{label}: expected exit 0, got {:?}; stderr={:?}",
        out.status,
        out.stderr
    );
    assert_eq!(recorded.len(), 1, "{label}: must not resend: {recorded:#?}");
    let resp = response_by_id(&out.responses, 2);
    assert_eq!(resp["result"]["isError"], true, "{label}: {resp:#?}");
    assert_eq!(
        resp["result"]["structuredContent"]["outcome"], expected_outcome,
        "{label}: {resp:#?}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("error content text");
    if let Some(substr) = expected_text_substr {
        assert!(
            text.contains(substr),
            "{label}: expected {substr:?} in {text:?}"
        );
    }
    assert_no_fallback_command(text);
}

#[test]
fn send_only_delivery_failed_is_error_not_done_and_preserves_reason() {
    check_single_delivery_reply(
        "delivery failed",
        json!({
            "id": 1,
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
        }),
        "not_done",
        Some("target tab has a draft"),
    );
}

#[test]
fn send_only_delivery_failed_with_unknown_or_legacy_uncertain_is_unknown() {
    check_single_delivery_reply(
        "delivery failed explicit unknown",
        json!({
            "id": 1,
            "ok": true,
            "result": {
                "deliveries": [
                    {
                        "id": 9,
                        "status": "failed",
                        "outcome": "unknown",
                        "reason": "connection lost"
                    }
                ]
            }
        }),
        "unknown",
        Some("connection lost"),
    );
    check_single_delivery_reply(
        "delivery failed legacy uncertain",
        json!({
            "id": 1,
            "ok": true,
            "result": {
                "deliveries": [
                    {
                        "id": 9,
                        "status": "failed",
                        "reason": "message is still in the input box after Enter"
                    }
                ]
            }
        }),
        "unknown",
        Some("still in the input box after Enter"),
    );
}

#[test]
fn send_only_delivery_starting_is_unconfirmed_unknown_and_not_resent() {
    check_single_delivery_reply(
        "delivery starting",
        json!({
            "id": 1,
            "ok": true,
            "result": {
                "deliveries": [
                    {
                        "id": 9,
                        "session_id": null,
                        "tab_id": "synthetic-tab-id",
                        "name": "worker",
                        "status": "starting"
                    }
                ]
            }
        }),
        "unknown",
        Some("starting"),
    );
}

#[test]
fn send_only_missing_empty_multi_invalid_or_malformed_deliveries_is_unknown() {
    let cases = [
        (
            "missing deliveries",
            json!({"id": 1, "ok": true, "result": {}}),
        ),
        (
            "empty deliveries",
            json!({"id": 1, "ok": true, "result": {"deliveries": []}}),
        ),
        (
            "multi deliveries",
            json!({
                "id": 1,
                "ok": true,
                "result": {
                    "deliveries": [
                        {"id": 1, "status": "delivered"},
                        {"id": 2, "status": "delivered"}
                    ]
                }
            }),
        ),
        (
            "invalid status",
            json!({
                "id": 1,
                "ok": true,
                "result": {
                    "deliveries": [
                        {"id": 1, "status": "queued_bogus"}
                    ]
                }
            }),
        ),
    ];
    for (label, reply) in cases {
        check_single_delivery_reply(label, reply, "unknown", None);
    }

    // Raw malformed JSON line from peer.
    let dir = PrivateDir::new("badjson");
    let fake_home = dir.home();
    let sock_path = dir.socket();
    let sock_str = sock_path.to_str().unwrap().to_owned();
    let req_count = Arc::new(AtomicU64::new(0));
    let req_count_peer = Arc::clone(&req_count);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_peer = Arc::clone(&stop);
    let listener = UnixListener::bind(&sock_path).expect("bind badjson socket");
    listener.set_nonblocking(true).expect("set nonblocking");
    let handle = thread::spawn(move || {
        while !stop_peer.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    req_count_peer.fetch_add(1, Ordering::Relaxed);
                    let _ = stream.write_all(b"not-valid-json\n");
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => thread::sleep(SOCKET_POLL),
                Err(_) => break,
            }
        }
    });
    let mut peer = CancelPeer {
        path: sock_path,
        stop,
        handle: Some(handle),
    };
    let out = run_mcp(
        &["mcp", "--send-only"],
        &fake_home,
        &bound_env(&sock_str),
        &[
            init_request(1),
            tool_call(
                2,
                "rusterm_send_message",
                json!({ "to": "unique-tab", "message": "malformed" }),
            ),
        ],
    );
    peer.finish();
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(req_count.load(Ordering::Relaxed), 1);
    let resp = response_by_id(&out.responses, 2);
    assert_eq!(resp["result"]["isError"], true, "{resp:#?}");
    assert_eq!(
        resp["result"]["structuredContent"]["outcome"], "unknown",
        "{resp:#?}"
    );
    if let Some(text) = resp["result"]["content"][0]["text"].as_str() {
        assert_no_fallback_command(text);
    }
}

#[test]
fn send_only_rejects_missing_or_blank_tab_socket() {
    let dir = PrivateDir::new("sockbind");
    let fake_home = dir.home();
    let sock = RecordingSocket::start(dir.socket(), |req| {
        Reply::Json(json!({"id": req["id"], "ok": true, "result": {}}))
    });
    let sock_str = sock.path.to_str().unwrap().to_owned();

    // Missing/blank RUSTERM_SOCKET cases live in `src/agy_msg_mcp.rs` unit
    // subprocess tests so no CLI invocation here can ever touch the real
    // default socket path.
    let cases: &[(&str, Vec<(&str, &str)>)] = &[
        (
            "missing RUSTERM_TAB_SOCKET",
            vec![
                ("RUSTERM_SOCKET", &sock_str),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
                ("RUSTERM_SESSION_ID", "42"),
            ],
        ),
        (
            "blank RUSTERM_TAB_SOCKET",
            vec![
                ("RUSTERM_SOCKET", &sock_str),
                ("RUSTERM_TAB_SOCKET", "   "),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
                ("RUSTERM_SESSION_ID", "42"),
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
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("error text");
        assert_no_fallback_command(text);
    }

    let recorded = sock.finish();
    assert!(
        recorded.is_empty(),
        "missing/blank socket binding must never write to socket: {recorded:#?}"
    );
}
