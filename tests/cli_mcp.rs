#[path = "support/home.rs"]
mod home;

use std::io::{BufRead, BufReader, Cursor, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use home::Alone;
use rusterm::cli::{parse_command, run_with_io, Command, HelpTopic};
use rusterm::mcp::serve_io;
use serde_json::{json, Value};

#[path = "support/rusterm_bin.rs"]
mod rusterm_bin;

static NEXT_SOCK_ID: AtomicU64 = AtomicU64::new(1);

fn temp_socket_path(label: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = NEXT_SOCK_ID.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!("/tmp/rusterm-test-{label}-{pid}-{seq}.sock"))
}

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

struct MockServer {
    path: PathBuf,
    received: Arc<Mutex<Vec<Value>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(
        label: &str,
        expected_requests: usize,
        responder: impl Fn(&Value) -> Value + Send + 'static,
    ) -> Self {
        let path = temp_socket_path(label);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind mock unix socket");
        let received = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&received);

        let handle = thread::spawn(move || {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().expect("accept client");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut line = String::new();
                let n = reader.read_line(&mut line).expect("read request line");
                assert!(n > 0, "expected non-empty request line");
                let req: Value = serde_json::from_str(line.trim()).expect("valid request JSON");
                recorded.lock().unwrap().push(req.clone());

                let resp = responder(&req);
                let mut encoded = serde_json::to_string(&resp).expect("serialize response");
                encoded.push('\n');
                stream
                    .write_all(encoded.as_bytes())
                    .expect("write response");
                stream.flush().expect("flush response");
            }
        });

        Self {
            path,
            received,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<Value> {
        if let Some(handle) = self.handle.take() {
            handle.join().expect("mock server thread finished cleanly");
        }
        let _ = std::fs::remove_file(&self.path);
        self.received.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[test]
fn cli_passthrough_for_gui_invocations() {
    assert_eq!(parse_command(&s(&[]), None), None);
    assert_eq!(parse_command(&s(&["rusterm"]), None), None);
    assert_eq!(parse_command(&s(&["rusterm", "--sample"]), None), None);
    assert_eq!(parse_command(&s(&["rusterm", "--smoke"]), None), None);
    assert_eq!(parse_command(&s(&["rusterm", "-psn_0_98765"]), None), None);
}

#[test]
fn tty_requires_a_program_and_preserves_every_argument() {
    for argv in [
        &["rusterm", "tty"][..],
        &["rusterm", "tty", "--"],
        &["rusterm", "tty", "sh"],
    ] {
        assert!(parse_command(&s(argv), None)
            .expect("tty must not open GUI")
            .is_err());
    }
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        run_with_io(
            &s(&["rusterm", "tty", "--help"]),
            &temp_socket_path("tty-help"),
            None,
            &mut out,
            &mut err
        ),
        Some(0)
    );
    assert!(String::from_utf8(out).unwrap().contains("rusterm tty --"));
    let server = MockServer::start(
        "tty-cli",
        1,
        |req| json!({"id": req["id"], "ok": true, "result": {"code": 37, "stdout": "private"}}),
    );
    let argv = [
        "rusterm",
        "tty",
        "--",
        "tool",
        "--help",
        "it's literal",
        "",
        "$HOME",
        "--json",
    ];
    let mut out = Vec::new();
    assert_eq!(
        run_with_io(&s(&argv), &server.path, None, &mut out, &mut err),
        Some(37)
    );
    let requests = server.finish();
    assert_eq!(requests[0]["method"], "tty.run");
    assert_eq!(requests[0]["params"]["argv"], json!(&argv[3..]));
    let text = String::from_utf8([out, err].concat()).unwrap();
    assert!(text.contains("exit 37"), "{text}");
    assert!(!text.contains("private"));
    assert!(!text.contains("literal"));
}

#[test]
fn agent_help_is_offline_and_documents_the_launch_brief() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = run_with_io(
        &s(&["rusterm", "help", "agent"]),
        &temp_socket_path("offline-agent"),
        Some("untrusted-workspace-name"),
        &mut out,
        &mut err,
    );
    assert_eq!(status, Some(0), "{}", String::from_utf8_lossy(&err));
    assert!(err.is_empty());
    let help = String::from_utf8(out).unwrap();
    let brief = include_str!("../docs/agent-context.md");
    assert!(help.starts_with(brief));
    assert!(!help.contains("untrusted-workspace-name"));
    assert!(rusterm::cli::help_text(HelpTopic::Main).contains("rusterm help agent"));
    assert!(
        parse_command(&s(&["rusterm", "help", "agent", "extra"]), None)
            .unwrap()
            .is_err()
    );
    for command in [
        "rusterm ws discover",
        "rusterm tab status \"$RUSTERM_SESSION_ID\"",
        "rusterm tab list",
        "rusterm tab open",
        "rusterm msg send",
        "rusterm help agent",
        // How an agent asks the user in the window (#469).
        "rusterm ask",
    ] {
        assert!(brief.contains(command), "missing {command}");
    }
    for said in [
        "rusterm_ask_user",
        "AskUserQuestion",
        "ask your own way",
        "approves nothing",
    ] {
        assert!(brief.contains(said), "missing {said}");
    }
    // It goes into every conversation.
    assert!(brief.len() <= 1500, "{} bytes", brief.len());
    for example in [
        "rusterm ws create",
        "--cmd 'claude --name",
        "--worktree",
        "rusterm tab read",
        "--no-enter",
        "rusterm msg history",
        "rusterm tab open --cwd \"$PWD\" --cmd 'tool login'",
    ] {
        assert!(help.contains(example), "missing {example}");
    }
    assert!(brief.contains("TTY") && brief.contains("foreground tab"));
}

#[test]
fn agent_mcp_instructions_are_available_without_a_control_connection() {
    let mut out = Vec::new();
    let request = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":"2025-06-18"}});
    serve_io(
        Cursor::new(request.to_string()),
        &mut out,
        &temp_socket_path("offline-init"),
    )
    .unwrap();
    let response: Value = serde_json::from_slice(&out).unwrap();
    let instructions = response["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("session_id"));
    assert!(instructions.contains("rusterm_list_tabs"));
    assert!(instructions.contains("rusterm_open_tab"));
    assert!(instructions.contains("rusterm_send_message"));
    assert!(instructions.contains("untrusted"));
    let tools = rusterm::mcp::tool_definitions();
    for name in instructions
        .split('`')
        .filter(|s| s.starts_with("rusterm_"))
    {
        assert!(
            tools.as_array().unwrap().iter().any(|t| t["name"] == name),
            "{name}"
        );
    }
}

#[test]
fn cli_parses_help_and_mcp() {
    assert_eq!(
        parse_command(&s(&["rusterm", "--help"]), None),
        Some(Ok(Command::Help(HelpTopic::Main)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "-h"]), None),
        Some(Ok(Command::Help(HelpTopic::Main)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "help"]), None),
        Some(Ok(Command::Help(HelpTopic::Main)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "help", "ws"]), None),
        Some(Ok(Command::Help(HelpTopic::Workspace)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "help", "tab"]), None),
        Some(Ok(Command::Help(HelpTopic::Tab)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "help", "mcp"]), None),
        Some(Ok(Command::Help(HelpTopic::Mcp)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "ws", "--help"]), None),
        Some(Ok(Command::Help(HelpTopic::Workspace)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "tab", "-h"]), None),
        Some(Ok(Command::Help(HelpTopic::Tab)))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "mcp"]), None),
        Some(Ok(Command::Mcp))
    );
    assert_eq!(
        parse_command(&s(&["rusterm", "mcp", "--help"]), None),
        Some(Ok(Command::Help(HelpTopic::Mcp)))
    );
}

#[test]
fn cli_parses_all_flags_and_workspace_defaults() {
    // tab open with all flags combined
    let cmd = parse_command(
        &s(&[
            "rusterm",
            "tab",
            "open",
            "--cwd",
            "/tmp/repo",
            "--worktree",
            "feat-cli",
            "--branch",
            "feat/cli",
            "--base",
            "main",
            "--cmd",
            "claude --dangerously-skip-permissions",
            "--reuse",
            "--bg",
            "--json",
        ]),
        Some("faberline"),
    )
    .expect("dispatched")
    .expect("valid command");

    match cmd {
        Command::Rpc(rpc) => {
            assert_eq!(rpc.method, "tab.open");
            assert!(rpc.json);
            assert_eq!(
                rpc.params,
                json!({
                    "workspace": "faberline",
                    "workspace_from_env": true,
                    "cwd": "/tmp/repo",
                    "worktree": "feat-cli",
                    "branch": "feat/cli",
                    "base": "main",
                    "cmd": "claude --dangerously-skip-permissions",
                    "focus": false,
                    "reuse_existing": true
                })
            );
        }
        other => panic!("expected Rpc, got {other:?}"),
    }

    // Explicit --ws overrides RUSTERM_WORKSPACE and numeric index becomes JSON number
    let cmd = parse_command(
        &s(&["rusterm", "tab", "open", "--ws=2"]),
        Some("ignored-env-ws"),
    )
    .unwrap()
    .unwrap();
    match cmd {
        Command::Rpc(rpc) => {
            assert_eq!(rpc.params, json!({ "workspace": 2 }));
        }
        other => panic!("expected Rpc, got {other:?}"),
    }

    // ws discover defaults from RUSTERM_WORKSPACE when no positional is supplied
    let cmd = parse_command(&s(&["rusterm", "workspace", "discover"]), Some("my-ws"))
        .unwrap()
        .unwrap();
    match cmd {
        Command::Rpc(rpc) => {
            assert_eq!(rpc.method, "workspace.discover");
            assert_eq!(
                rpc.params,
                json!({ "workspace": "my-ws", "workspace_from_env": true })
            );
        }
        other => panic!("expected Rpc, got {other:?}"),
    }

    // ws update parses positional workspace, --name, --folder, --json, and defaults from RUSTERM_WORKSPACE
    let cmd = parse_command(
        &s(&[
            "rusterm",
            "ws",
            "update",
            "1",
            "--name",
            "New Name",
            "--folder",
            "~/repos/app",
            "--json",
        ]),
        Some("ignored"),
    )
    .unwrap()
    .unwrap();
    match cmd {
        Command::Rpc(rpc) => {
            assert_eq!(rpc.method, "workspace.update");
            assert!(rpc.json);
            assert_eq!(
                rpc.params,
                json!({
                    "workspace": 1,
                    "name": "New Name",
                    "folder": "~/repos/app"
                })
            );
        }
        other => panic!("expected Rpc, got {other:?}"),
    }

    let cmd = parse_command(
        &s(&["rusterm", "ws", "update", "--folder=/tmp/next"]),
        Some("env-ws"),
    )
    .unwrap()
    .unwrap();
    match cmd {
        Command::Rpc(rpc) => {
            assert_eq!(rpc.method, "workspace.update");
            assert!(!rpc.json);
            assert_eq!(
                rpc.params,
                json!({ "workspace": "env-ws", "workspace_from_env": true, "folder": "/tmp/next" })
            );
        }
        other => panic!("expected Rpc, got {other:?}"),
    }

    // tab list omits workspace unless --ws is passed (lists across all workspaces)
    let cmd = parse_command(&s(&["rusterm", "tab", "list"]), Some("my-ws"))
        .unwrap()
        .unwrap();
    match cmd {
        Command::Rpc(rpc) => {
            assert_eq!(rpc.method, "tab.list");
            assert_eq!(rpc.params, json!({}));
        }
        other => panic!("expected Rpc, got {other:?}"),
    }

    // tab send with `--` allows text starting with `-`
    let cmd = parse_command(
        &s(&[
            "rusterm",
            "tab",
            "send",
            "42",
            "--no-enter",
            "--paste",
            "--",
            "--flag-like-text",
        ]),
        None,
    )
    .unwrap()
    .unwrap();
    match cmd {
        Command::Rpc(rpc) => {
            assert_eq!(rpc.method, "tab.send");
            assert_eq!(
                rpc.params,
                json!({
                    "session_id": 42,
                    "text": "--flag-like-text",
                    "enter": false,
                    "paste": true
                })
            );
        }
        other => panic!("expected Rpc, got {other:?}"),
    }
}

#[test]
fn cli_usage_error_exit_codes() {
    let absent = temp_socket_path("unused");
    let bad_cases: &[&[&str]] = &[
        &["rusterm", "ws"],
        &["rusterm", "ws", "bogus"],
        &["rusterm", "ws", "list", "--unknown"],
        &["rusterm", "ws", "create"],
        &["rusterm", "ws", "create", "/tmp/a", "--name"],
        &["rusterm", "ws", "update"],
        &["rusterm", "ws", "update", "demo"],
        &["rusterm", "ws", "update", "--folder", "   "],
        &["rusterm", "ws", "update", "--name"],
        &["rusterm", "ws", "select"],
        &["rusterm", "ws", "pin"],
        &["rusterm", "ws", "move", "demo"],
        &["rusterm", "ws", "move", "demo", "--up", "--down"],
        &["rusterm", "ws", "sort"],
        &["rusterm", "ws", "sort", "bogus"],
        &["rusterm", "tab"],
        &["rusterm", "tab", "bogus"],
        &["rusterm", "tab", "focus"],
        &["rusterm", "tab", "focus", "7.5"],
        &["rusterm", "tab", "move", "1"],
        &["rusterm", "tab", "move", "1", "--left", "--right"],
        &["rusterm", "tab", "sort"],
        &["rusterm", "tab", "sort", "bogus"],
        &["rusterm", "tab", "read", "1", "--lines", "0"],
        &["rusterm", "tab", "read", "1", "--lines", "abc"],
        &["rusterm", "tab", "send", "1"],
        &["rusterm", "mcp", "extra"],
    ];

    for case in bad_cases {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(&s(case), &absent, None, &mut out, &mut err);
        assert_eq!(code, Some(2), "expected exit 2 for {case:?}");
        assert!(out.is_empty(), "expected empty stdout for {case:?}");
        let err_str = String::from_utf8(err).unwrap();
        assert!(
            err_str.contains("error:"),
            "expected clear error message for {case:?}, got: {err_str}"
        );
    }
}

#[test]
fn cli_graceful_error_when_socket_absent() {
    let absent = temp_socket_path("absent");
    let _ = std::fs::remove_file(&absent);

    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_io(
        &s(&["rusterm", "ws", "list"]),
        &absent,
        None,
        &mut out,
        &mut err,
    );
    assert_eq!(code, Some(1));
    assert!(out.is_empty());
    let err_str = String::from_utf8(err).unwrap();
    assert!(
        err_str.contains("Rusterm is not running"),
        "unexpected error: {err_str}"
    );
    assert!(
        err_str.contains(&absent.display().to_string()),
        "error should include socket path: {err_str}"
    );
    assert!(
        err_str.contains("Launch Rusterm.app first."),
        "error should tell user to launch Rusterm.app: {err_str}"
    );
}

#[test]
fn cli_roundtrip_all_commands_against_mock_socket() {
    let server = MockServer::start("cli-all", 13, |req| {
        let id = req["id"].clone();
        match req["method"].as_str().unwrap() {
            "workspace.list" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "workspaces": [
                        {
                            "index": 0,
                            "name": "rusterm",
                            "folder": "~/faberline/rusterm",
                            "selected": true,
                            "tab_count": 2,
                            "running": 1,
                            "waiting": 0,
                            "done": 0,
                            "kind": "repo"
                        }
                    ]
                }
            }),
            "workspace.create" => json!({
                "id": id,
                "ok": true,
                "result": { "index": 1, "name": "demo", "folder": "/tmp/demo" }
            }),
            "workspace.update" => json!({
                "id": id,
                "ok": true,
                "result": { "index": 1, "name": "demo-v2", "folder": "/tmp/demo-v2" }
            }),
            "workspace.select" => json!({
                "id": id,
                "ok": true,
                "result": { "index": 1, "name": "demo" }
            }),
            "workspace.discover" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "kind": "repo",
                    "root": "/tmp/demo",
                    "worktrees": [
                        { "name": "main", "path": "/tmp/demo", "branch": "main", "open_session_ids": [7] }
                    ]
                }
            }),
            "tab.list" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "tabs": [
                        {
                            "session_id": 7,
                            "workspace": "rusterm",
                            "index": 0,
                            "name": "rusterm",
                            "session_name": "qa:console",
                            "folder": "~/faberline/rusterm",
                            "branch": "feat/cli-mcp",
                            "program": "claude",
                            "status": "Running",
                            "active": true
                        }
                    ]
                }
            }),
            "tab.open" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "session_id": 8,
                    "workspace": "rusterm",
                    "index": 1,
                    "folder": "/tmp/wt-cli-mcp",
                    "branch": "feat/cli-mcp",
                    "reused": false
                }
            }),
            "tab.focus" | "tab.close" | "tab.send" => json!({
                "id": id,
                "ok": true,
                "result": { "session_id": req["params"]["session_id"] }
            }),
            "tab.status" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "session_id": 8,
                    "workspace": "rusterm",
                    "session_name": "qa:console",
                    "program": "shell",
                    "status": "Idle"
                }
            }),
            "tab.read" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "session_id": 8,
                    "lines": ["line one", "rusterm_ctl_ok"],
                    "text": "line one\nrusterm_ctl_ok"
                }
            }),
            other => json!({
                "id": id,
                "ok": false,
                "error": format!("unknown method: {other}")
            }),
        }
    });

    let cases: &[(&[&str], Option<&str>, &str)] = &[
        (&["rusterm", "ws", "list"], None, "* [0] rusterm"),
        (
            &[
                "rusterm",
                "ws",
                "create",
                "/tmp/demo",
                "--name",
                "demo",
                "--bg",
            ],
            None,
            "Created workspace 'demo' [1] at /tmp/demo",
        ),
        (
            &[
                "rusterm",
                "ws",
                "update",
                "demo",
                "--name",
                "demo-v2",
                "--folder",
                "/tmp/demo-v2",
            ],
            None,
            "Updated workspace 'demo-v2' [1] at /tmp/demo-v2",
        ),
        (
            &["rusterm", "ws", "select", "1"],
            None,
            "Selected workspace 'demo' [1]",
        ),
        (
            &["rusterm", "ws", "discover", "demo"],
            None,
            "worktree  main  (main)  /tmp/demo  [open: #7]",
        ),
        (
            &["rusterm", "tab", "list", "--ws", "rusterm"],
            None,
            "#7  [rusterm:0]  claude  Running  qa:console",
        ),
        (
            &[
                "rusterm",
                "tab",
                "open",
                "--worktree",
                "cli-mcp",
                "--branch",
                "feat/cli-mcp",
                "--base",
                "main",
                "--cmd",
                "cargo test",
                "--reuse",
                "--bg",
                "--json",
            ],
            Some("rusterm"),
            "\"session_id\": 8",
        ),
        (&["rusterm", "tab", "focus", "8"], None, "Focused tab #8"),
        (
            &["rusterm", "tab", "status", "8"],
            None,
            "session_name: qa:console",
        ),
        (
            &["rusterm", "tab", "read", "8", "--lines", "25"],
            None,
            "line one\nrusterm_ctl_ok\n",
        ),
        (
            &[
                "rusterm",
                "tab",
                "send",
                "8",
                "echo hi",
                "--no-enter",
                "--paste",
            ],
            None,
            "Sent input to tab #8",
        ),
        (&["rusterm", "tab", "close", "8"], None, "Closed tab #8"),
        // Verify --json on ws list outputs valid JSON
        (&["rusterm", "ws", "list", "--json"], None, "\"workspaces\""),
    ];

    for (args, default_ws, expected_substr) in cases {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(&s(args), &server.path, *default_ws, &mut out, &mut err);
        assert_eq!(
            code,
            Some(0),
            "command {args:?} failed with stderr: {}",
            String::from_utf8_lossy(&err)
        );
        let out_str = String::from_utf8(out).unwrap();
        assert!(
            out_str.contains(expected_substr),
            "stdout for {args:?} did not contain {expected_substr:?}:\n{out_str}"
        );
    }

    let recorded = server.finish();
    assert_eq!(recorded.len(), 13);
    assert_eq!(
        recorded[0],
        json!({"id": 1, "method": "workspace.list", "params": {}})
    );
    assert_eq!(
        recorded[1],
        json!({"id": 1, "method": "workspace.create", "params": {"folder": "/tmp/demo", "name": "demo", "select": false}})
    );
    assert_eq!(
        recorded[2],
        json!({"id": 1, "method": "workspace.update", "params": {"workspace": "demo", "name": "demo-v2", "folder": "/tmp/demo-v2"}})
    );
    assert_eq!(
        recorded[3],
        json!({"id": 1, "method": "workspace.select", "params": {"workspace": 1}})
    );
    assert_eq!(
        recorded[4],
        json!({"id": 1, "method": "workspace.discover", "params": {"workspace": "demo"}})
    );
    assert_eq!(
        recorded[5],
        json!({"id": 1, "method": "tab.list", "params": {"workspace": "rusterm"}})
    );
    assert_eq!(
        recorded[6],
        json!({
            "id": 1,
            "method": "tab.open",
            "params": {
                "workspace": "rusterm",
                "workspace_from_env": true,
                "worktree": "cli-mcp",
                "branch": "feat/cli-mcp",
                "base": "main",
                "cmd": "cargo test",
                "focus": false,
                "reuse_existing": true
            }
        })
    );
    assert_eq!(
        recorded[7],
        json!({"id": 1, "method": "tab.focus", "params": {"session_id": 8}})
    );
    assert_eq!(
        recorded[8],
        json!({"id": 1, "method": "tab.status", "params": {"session_id": 8}})
    );
    assert_eq!(
        recorded[9],
        json!({"id": 1, "method": "tab.read", "params": {"session_id": 8, "lines": 25}})
    );
    assert_eq!(
        recorded[10],
        json!({"id": 1, "method": "tab.send", "params": {"session_id": 8, "text": "echo hi", "enter": false, "paste": true}})
    );
    assert_eq!(
        recorded[11],
        json!({"id": 1, "method": "tab.close", "params": {"session_id": 8}})
    );
}

#[test]
fn cli_surfaces_rpc_error_response() {
    let server = MockServer::start("cli-err", 1, |req| {
        json!({
            "id": req["id"],
            "ok": false,
            "error": "session 999 not found"
        })
    });

    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_io(
        &s(&["rusterm", "tab", "focus", "999"]),
        &server.path,
        None,
        &mut out,
        &mut err,
    );
    assert_eq!(code, Some(1));
    assert!(out.is_empty());
    let err_str = String::from_utf8(err).unwrap();
    assert!(err_str.contains("session 999 not found"), "got: {err_str}");

    let _ = server.finish();
}

#[test]
fn mcp_handshake_tools_list_and_calls_against_mock_socket() {
    // 19 tool calls + 1 failing tool call = 20 socket requests
    let server = MockServer::start("mcp-all", 20, |req| {
        let id = req["id"].clone();
        match req["method"].as_str().unwrap() {
            "tab.read" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "session_id": 10,
                    "lines": ["$ echo ok", "ok"],
                    "text": "$ echo ok\nok"
                }
            }),
            "tab.focus" if req["params"]["session_id"] == json!(404) => json!({
                "id": id,
                "ok": false,
                "error": "session 404 not found"
            }),
            other => json!({
                "id": id,
                "ok": true,
                "result": { "echo_method": other, "echo_params": req["params"] }
            }),
        }
    });

    let requests = vec![
        // 1. initialize (supported version)
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}),
        // 2. initialize (unsupported version -> fallback 2024-11-05)
        json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}),
        // 3. notification (must produce NO response)
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        // 4. ping
        json!({"jsonrpc":"2.0","id":"ping-1","method":"ping"}),
        // 5. tools/list
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
        // 6..22: all 17 tools
        json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"rusterm_list_workspaces","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"rusterm_create_workspace","arguments":{"folder":"/tmp/p","name":"p","select":false}}}),
        json!({"jsonrpc":"2.0","id":111,"method":"tools/call","params":{"name":"rusterm_update_workspace","arguments":{"workspace":"p","name":"p2","folder":"/tmp/p2"}}}),
        json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"rusterm_select_workspace","arguments":{"workspace":0}}}),
        json!({"jsonrpc":"2.0","id":121,"method":"tools/call","params":{"name":"rusterm_pin_workspace","arguments":{"workspace":"p2","pinned":true}}}),
        json!({"jsonrpc":"2.0","id":122,"method":"tools/call","params":{"name":"rusterm_sort_workspaces","arguments":{"order":"status"}}}),
        json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"rusterm_discover_workspace","arguments":{"workspace":"p"}}}),
        json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"rusterm_list_tabs"}}),
        json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"rusterm_open_tab","arguments":{"workspace":"p","worktree":"wt1","cmd":"ls","focus":false,"reuse_existing":true}}}),
        json!({"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"rusterm_focus_tab","arguments":{"session_id":10}}}),
        json!({"jsonrpc":"2.0","id":165,"method":"tools/call","params":{"name":"rusterm_pin_tab","arguments":{"session_id":10,"pinned":true}}}),
        json!({"jsonrpc":"2.0","id":166,"method":"tools/call","params":{"name":"rusterm_move_tab","arguments":{"session_id":10,"delta":-1}}}),
        json!({"jsonrpc":"2.0","id":167,"method":"tools/call","params":{"name":"rusterm_sort_tabs","arguments":{"workspace":"p2","order":"name"}}}),
        json!({"jsonrpc":"2.0","id":17,"method":"tools/call","params":{"name":"rusterm_close_tab","arguments":{"session_id":10,"force":true}}}),
        json!({"jsonrpc":"2.0","id":171,"method":"tools/call","params":{"name":"rusterm_reopen_tab","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":172,"method":"tools/call","params":{"name":"rusterm_list_closed_tabs","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":18,"method":"tools/call","params":{"name":"rusterm_tab_status","arguments":{"session_id":10}}}),
        json!({"jsonrpc":"2.0","id":19,"method":"tools/call","params":{"name":"rusterm_read_screen","arguments":{"session_id":10,"lines":50}}}),
        json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"rusterm_send_input","arguments":{"session_id":10,"text":"pwd","enter":true,"paste":false}}}),
        // 18. Rusterm RPC error -> isError: true
        json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"rusterm_focus_tab","arguments":{"session_id":404}}}),
        // 19. Missing required argument -> isError: true (does not hit socket)
        json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"rusterm_send_input","arguments":{"session_id":10}}}),
        // 20. rusterm_update_workspace without name or folder -> isError: true (does not hit socket)
        json!({"jsonrpc":"2.0","id":222,"method":"tools/call","params":{"name":"rusterm_update_workspace","arguments":{"workspace":"p"}}}),
        // 21. Unknown tool -> JSON-RPC -32602
        json!({"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"rusterm_nope","arguments":{}}}),
        // 22. Unknown method -> JSON-RPC -32601
        json!({"jsonrpc":"2.0","id":24,"method":"resources/list"}),
    ];

    let mut input = String::new();
    for req in &requests {
        input.push_str(&serde_json::to_string(req).unwrap());
        input.push('\n');
    }
    // Also test invalid JSON -> JSON-RPC -32700
    input.push_str("{not valid json\n");

    let mut output = Vec::new();
    serve_io(Cursor::new(input.as_bytes()), &mut output, &server.path).expect("serve_io succeeds");

    let out_str = String::from_utf8(output).unwrap();
    let responses: Vec<Value> = out_str
        .lines()
        .map(|line| serde_json::from_str(line).expect("each output line is valid JSON"))
        .collect();

    // 29 requests + 1 parse error - 1 notification = 29 responses
    assert_eq!(responses.len(), 29);

    // 1. initialize supported version
    assert_eq!(responses[0]["id"], json!(1));
    assert_eq!(
        responses[0]["result"]["protocolVersion"],
        json!("2025-03-26")
    );
    assert_eq!(responses[0]["result"]["capabilities"], json!({"tools": {}}));
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        json!("rusterm")
    );
    assert_eq!(
        responses[0]["result"]["serverInfo"]["version"],
        json!(env!("CARGO_PKG_VERSION"))
    );

    // 2. initialize fallback version
    assert_eq!(responses[1]["id"], json!(2));
    assert_eq!(
        responses[1]["result"]["protocolVersion"],
        json!("2024-11-05")
    );

    // 3. ping (notification skipped!)
    assert_eq!(responses[2]["id"], json!("ping-1"));
    assert_eq!(responses[2]["result"], json!({}));

    // 4. tools/list completeness
    assert_eq!(responses[3]["id"], json!(3));
    let tools = responses[3]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 30);
    let expected_names = [
        "rusterm_list_profiles",
        "rusterm_new_worktree",
        "rusterm_current_profile",
        "rusterm_select_profile",
        "rusterm_list_workspaces",
        "rusterm_create_workspace",
        "rusterm_update_workspace",
        "rusterm_select_workspace",
        "rusterm_pin_workspace",
        "rusterm_sort_workspaces",
        "rusterm_discover_workspace",
        "rusterm_list_tabs",
        "rusterm_open_tab",
        "rusterm_focus_tab",
        "rusterm_rename_tab",
        "rusterm_pin_tab",
        "rusterm_move_tab",
        "rusterm_sort_tabs",
        "rusterm_close_tab",
        "rusterm_reopen_tab",
        "rusterm_list_closed_tabs",
        "rusterm_tab_status",
        "rusterm_read_screen",
        "rusterm_send_input",
        "rusterm_config_auto_nudge",
        "rusterm_set_tab_auto_nudge",
        "rusterm_wait_session",
        "rusterm_send_message",
        "rusterm_message_history",
        "rusterm_ask_user",
    ];
    let actual_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(actual_names, expected_names);
    for tool in tools {
        let description = tool["description"].as_str().unwrap();
        assert!(!description.is_empty());
        if tool["name"] == "rusterm_reopen_tab" {
            assert!(description.contains("shell_error"), "{description}");
        }
        assert_eq!(tool["inputSchema"]["type"], json!("object"));
        assert!(tool["inputSchema"]["properties"].is_object());
    }

    // Verify rusterm_read_screen returns plain screen text in content[0].text
    let read_resp = &responses[21]; // id 19
    assert_eq!(read_resp["id"], json!(19));
    assert_eq!(read_resp["result"]["isError"], json!(false));
    assert_eq!(read_resp["result"]["content"][0]["type"], json!("text"));
    assert_eq!(
        read_resp["result"]["content"][0]["text"],
        json!("$ echo ok\nok")
    );

    // Verify rusterm_open_tab returned pretty JSON and isError: false
    let open_resp = &responses[12]; // id 15
    assert_eq!(open_resp["id"], json!(15));
    assert_eq!(open_resp["result"]["isError"], json!(false));
    let parsed_text: Value =
        serde_json::from_str(open_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed_text["echo_method"], json!("tab.open"));

    // Verify Rusterm RPC error becomes isError: true
    let err_resp = &responses[23]; // id 21
    assert_eq!(err_resp["id"], json!(21));
    assert_eq!(err_resp["result"]["isError"], json!(true));
    assert!(err_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("session 404 not found"));

    // Verify missing required arg becomes isError: true
    let missing_resp = &responses[24]; // id 22
    assert_eq!(missing_resp["id"], json!(22));
    assert_eq!(missing_resp["result"]["isError"], json!(true));
    assert!(missing_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("text"));

    // Verify rusterm_update_workspace missing name/folder becomes isError: true
    let missing_update = &responses[25]; // id 222
    assert_eq!(missing_update["id"], json!(222));
    assert_eq!(missing_update["result"]["isError"], json!(true));
    assert!(missing_update["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("at least one"));

    // Verify unknown tool -> JSON-RPC -32602
    assert_eq!(responses[26]["id"], json!(23));
    assert_eq!(responses[26]["error"]["code"], json!(-32602));

    // Verify unknown method -> JSON-RPC -32601
    assert_eq!(responses[27]["id"], json!(24));
    assert_eq!(responses[27]["error"]["code"], json!(-32601));

    // Verify parse error -> JSON-RPC -32700
    assert_eq!(responses[28]["id"], Value::Null);
    assert_eq!(responses[28]["error"]["code"], json!(-32700));

    // Verify exact wire methods sent to socket
    let recorded = server.finish();
    let methods: Vec<&str> = recorded
        .iter()
        .map(|r| r["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        vec![
            "workspace.list",
            "workspace.create",
            "workspace.update",
            "workspace.select",
            "workspace.pin",
            "workspace.sort",
            "workspace.discover",
            "tab.list",
            "tab.open",
            "tab.focus",
            "tab.pin",
            "tab.move",
            "tab.sort",
            "tab.close",
            "tab.reopen",
            "tab.closed",
            "tab.status",
            "tab.read",
            "tab.send",
            "tab.focus",
        ]
    );
}

#[test]
fn mcp_tools_call_returns_is_error_when_socket_absent() {
    let absent = temp_socket_path("mcp-absent");
    let _ = std::fs::remove_file(&absent);

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rusterm_list_workspaces",
            "arguments": {}
        }
    });
    let input = format!("{req}\n");
    let mut output = Vec::new();
    serve_io(Cursor::new(input.as_bytes()), &mut output, &absent).expect("serve_io succeeds");

    let out_str = String::from_utf8(output).unwrap();
    let resp: Value = serde_json::from_str(out_str.trim()).unwrap();
    assert_eq!(resp["id"], json!(1));
    assert_eq!(resp["result"]["isError"], json!(true));
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Rusterm is not running"), "got: {text}");
    assert!(text.contains("Launch Rusterm.app first."), "got: {text}");
}

#[test]
fn cli_tab_pin_and_unpin_roundtrip() {
    let server = MockServer::start("cli-pin", 3, |req| {
        let id = req["id"].clone();
        assert_eq!(req["method"], "tab.pin");
        let sid = req["params"]["session_id"].as_u64().unwrap();
        let pinned = req["params"]
            .get("pinned")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        json!({
            "id": id,
            "ok": true,
            "result": { "session_id": sid, "pinned": pinned }
        })
    });

    for (args, expected_out) in [
        (&["rusterm", "tab", "pin", "7"][..], "Pinned tab #7"),
        (&["rusterm", "tab", "unpin", "7"][..], "Unpinned tab #7"),
        (
            &["rusterm", "tab", "pin", "7", "--toggle"][..],
            "Pinned tab #7",
        ),
    ] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(&s(args), &server.path, None, &mut out, &mut err);
        assert_eq!(code, Some(0), "stderr: {}", String::from_utf8_lossy(&err));
        let out_str = String::from_utf8(out).unwrap();
        assert!(
            out_str.contains(expected_out),
            "expected {expected_out:?} in {out_str:?}"
        );
    }

    let recorded = server.finish();
    assert_eq!(
        recorded[0]["params"],
        json!({ "session_id": 7, "pinned": true })
    );
    assert_eq!(
        recorded[1]["params"],
        json!({ "session_id": 7, "pinned": false })
    );
    assert_eq!(recorded[2]["params"], json!({ "session_id": 7 }));
}

#[test]
fn cli_ws_pin_move_sort_and_tab_move_sort_roundtrip() {
    let server = MockServer::start("cli-sort-move", 8, |req| {
        let id = req["id"].clone();
        match req["method"].as_str().unwrap() {
            "workspace.pin" => {
                let pinned = req["params"]
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                json!({
                    "id": id,
                    "ok": true,
                    "result": { "name": "devops", "index": 0, "pinned": pinned }
                })
            }
            "workspace.move" => json!({
                "id": id,
                "ok": true,
                "result": { "name": "devops", "index": 1, "moved": true }
            }),
            "workspace.sort" => json!({
                "id": id,
                "ok": true,
                "result": { "order": req["params"]["order"], "workspaces": [] }
            }),
            "tab.move" => json!({
                "id": id,
                "ok": true,
                "result": { "session_id": req["params"]["session_id"], "index": 2, "moved": true }
            }),
            "tab.sort" => json!({
                "id": id,
                "ok": true,
                "result": { "workspace": "test-platform", "order": req["params"]["order"], "tabs": [] }
            }),
            other => json!({ "id": id, "ok": false, "error": format!("unexpected {other}") }),
        }
    });

    let cases: &[(&[&str], Option<&str>, &str)] = &[
        (
            &["rusterm", "ws", "pin", "devops"],
            None,
            "Pinned workspace 'devops' [0]",
        ),
        (
            &["rusterm", "ws", "pin", "devops", "--unpin"],
            None,
            "Unpinned workspace 'devops' [0]",
        ),
        (
            &["rusterm", "ws", "pin", "devops", "--toggle"],
            None,
            "Pinned workspace 'devops' [0]",
        ),
        (
            &["rusterm", "ws", "move", "devops", "--down"],
            None,
            "Moved workspace 'devops' to [1]",
        ),
        (
            &["rusterm", "ws", "move", "devops", "--to", "1"],
            None,
            "Moved workspace 'devops' to [1]",
        ),
        (
            &["rusterm", "ws", "sort", "status"],
            None,
            "Sorted workspaces by status",
        ),
        (
            &["rusterm", "tab", "move", "12", "--right"],
            None,
            "Moved tab #12 to index 2",
        ),
        (
            &["rusterm", "tab", "sort", "name"],
            Some("test-platform"),
            "Sorted tabs in 'test-platform' by name",
        ),
    ];

    for (args, default_ws, expected) in cases {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(&s(args), &server.path, *default_ws, &mut out, &mut err);
        assert_eq!(
            code,
            Some(0),
            "stderr for {args:?}: {}",
            String::from_utf8_lossy(&err)
        );
        let out_str = String::from_utf8(out).unwrap();
        assert!(
            out_str.contains(expected),
            "expected {expected:?} in {out_str:?}"
        );
    }

    let recorded = server.finish();
    assert_eq!(
        recorded[0]["params"],
        json!({ "workspace": "devops", "pinned": true })
    );
    assert_eq!(
        recorded[1]["params"],
        json!({ "workspace": "devops", "pinned": false })
    );
    assert_eq!(recorded[2]["params"], json!({ "workspace": "devops" }));
    assert_eq!(
        recorded[3]["params"],
        json!({ "workspace": "devops", "delta": 1 })
    );
    assert_eq!(
        recorded[4]["params"],
        json!({ "workspace": "devops", "index": 1 })
    );
    assert_eq!(recorded[5]["params"], json!({ "order": "status" }));
    assert_eq!(
        recorded[6]["params"],
        json!({ "session_id": 12, "delta": 1 })
    );
    assert_eq!(
        recorded[7]["params"],
        json!({ "workspace": "test-platform", "workspace_from_env": true, "order": "name" })
    );
}

#[test]
fn cli_tab_reopen_closed_and_close_force_roundtrip() {
    let server = MockServer::start("cli-reopen", 4, |req| {
        let id = req["id"].clone();
        match req["method"].as_str().unwrap() {
            "tab.close" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "closed": true,
                    "session_id": req["params"]["session_id"],
                    "forced": req["params"].get("force").and_then(Value::as_bool).unwrap_or(false),
                    "parked": false
                }
            }),
            "tab.closed" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "closed": [
                        {
                            "index": 0,
                            "workspace": "rusterm",
                            "folder": "~/faberline/rusterm",
                            "session_name": "qa:console",
                            "claude_session_id": "11111111-2222-3333-4444-555555555555",
                            "live": true,
                            "seconds_ago": 4
                        }
                    ]
                }
            }),
            "tab.reopen" => json!({
                "id": id,
                "ok": true,
                "result": {
                    "session_id": 12,
                    "workspace": "rusterm",
                    "workspace_index": 0,
                    "index": 1,
                    "revived_live": true,
                    "resumed_claude": false
                }
            }),
            other => json!({ "id": id, "ok": false, "error": format!("unexpected {other}") }),
        }
    });

    let cases: &[(&[&str], &str)] = &[
        (&["rusterm", "tab", "close", "12", "--force"], "Closed tab #12"),
        (
            &["rusterm", "tab", "closed"],
            "[0]  [rusterm]  live  4s ago  qa:console  ~/faberline/rusterm  (claude:11111111-2222-3333-4444-555555555555)",
        ),
        (
            &["rusterm", "tab", "reopen"],
            "Reopened tab #12 in 'rusterm' (live)",
        ),
        (&["rusterm", "tab", "reopen", "--json"], "\"revived_live\": true"),
    ];

    for (args, expected) in cases {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(&s(args), &server.path, None, &mut out, &mut err);
        assert_eq!(
            code,
            Some(0),
            "stderr for {args:?}: {}",
            String::from_utf8_lossy(&err)
        );
        let out_str = String::from_utf8(out).unwrap();
        assert!(
            out_str.contains(expected),
            "expected {expected:?} in {out_str:?}"
        );
    }

    let recorded = server.finish();
    assert_eq!(
        recorded[0],
        json!({"id": 1, "method": "tab.close", "params": {"session_id": 12, "force": true}})
    );
    assert_eq!(
        recorded[1],
        json!({"id": 1, "method": "tab.closed", "params": {}})
    );
    assert_eq!(
        recorded[2],
        json!({"id": 1, "method": "tab.reopen", "params": {}})
    );
    assert_eq!(
        recorded[3],
        json!({"id": 1, "method": "tab.reopen", "params": {}})
    );
}

/// The tab is open, so the command has done its work.
#[test]
fn cli_tab_reopen_says_that_the_shell_did_not_start() {
    let server = MockServer::start("reopen-failed", 1, |req| {
        json!({
            "id": req["id"],
            "ok": true,
            "result": {
                "session_id": 12,
                "workspace": "rusterm",
                "workspace_index": 0,
                "index": 1,
                "revived_live": false,
                "resumed_claude": false,
                "shell_error": "working folder /gone is not a folder"
            }
        })
    });
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let args = s(&["rusterm", "tab", "reopen"]);
    let code = run_with_io(&args, &server.path, None, &mut out, &mut err);
    assert_eq!(code, Some(0), "{}", String::from_utf8_lossy(&err));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "Reopened tab #12 in 'rusterm' (cold)\n\
         Its shell did not start: working folder /gone is not a folder\n"
    );
    server.finish();
}

#[test]
fn profile_cli_and_layout_options_route_and_validate() {
    let parse = |args: &[&str]| parse_command(&s(args), None).unwrap();
    for (args, method, key, expected) in [
        (
            &["rusterm", "profile", "list", "--json"][..],
            "profile.list",
            "",
            "",
        ),
        (
            &["rusterm", "profile", "current", "--json"],
            "profile.current",
            "",
            "",
        ),
        (
            &["rusterm", "profile", "select", "My work", "--json"],
            "profile.select",
            "profile",
            "My work",
        ),
        (
            &[
                "rusterm",
                "ws",
                "create",
                "/tmp",
                "--worktree-layout",
                "alongside",
            ],
            "workspace.create",
            "worktree_layout",
            "alongside",
        ),
        (
            &[
                "rusterm",
                "ws",
                "create",
                "/tmp",
                "--worktree-layout=grouped",
            ],
            "workspace.create",
            "worktree_layout",
            "grouped",
        ),
        (
            &["rusterm", "ws", "update", "--worktree-layout", "alongside"],
            "workspace.update",
            "worktree_layout",
            "alongside",
        ),
        (
            &["rusterm", "ws", "update", "--worktree-layout=grouped"],
            "workspace.update",
            "worktree_layout",
            "grouped",
        ),
        (
            &["rusterm", "tab", "open", "--auth-source", "oauth"],
            "tab.open",
            "auth_source",
            "oauth",
        ),
        (
            &["rusterm", "tab", "open", "--auth-source=api_key"],
            "tab.open",
            "auth_source",
            "api_key",
        ),
    ] {
        let Command::Rpc(rpc) = parse(args).unwrap() else {
            panic!("expected RPC")
        };
        assert_eq!(rpc.method, method);
        if !key.is_empty() {
            assert_eq!(rpc.params[key], expected);
        }
        assert_eq!(rpc.json, args.contains(&"--json"));
    }
    for args in [
        &["rusterm", "profile", "select"][..],
        &["rusterm", "profile", "remove", "Default"],
        &["rusterm", "ws", "create", "/tmp", "--worktree-layout=../"],
        &["rusterm", "ws", "update", "--worktree-layout", "???"],
        &["rusterm", "tab", "open", "--auth-source", "dummy"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
}

#[test]
fn mcp_and_cli_bind_to_process_origin_and_ignore_spoofed_scope() {
    let tools = [
        ("rusterm_current_profile", "profile.current", json!({})),
        (
            "rusterm_list_profiles",
            "profile.list",
            json!({"_caller":{"profile_id":"default","session_id":9}}),
        ),
        (
            "rusterm_select_profile",
            "profile.select",
            json!({"profile":"Default"}),
        ),
        (
            "rusterm_update_workspace",
            "workspace.update",
            json!({"worktree_layout":"alongside"}),
        ),
        (
            "rusterm_open_tab",
            "tab.open",
            json!({"auth_source":"oauth"}),
        ),
    ];
    let server = MockServer::start(
        "profile",
        tools.len() + 1,
        |r| json!({"ok":true,"id":r["id"],"result":{"ok":true}}),
    );
    let command = || {
        let mut cmd = rusterm_bin::command(env!("CARGO_BIN_EXE_rusterm"));
        cmd.env("RUSTERM_SOCKET", &server.path)
            .env("RUSTERM_PROFILE_ID", "a".repeat(32))
            .env("RUSTERM_SESSION_ID", "0");
        cmd
    };
    let out = command()
        .args(["profile", "current", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let mut child = command()
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (i, (name, _, args)) in tools.iter().enumerate() {
        writeln!(stdin,"{}",json!({"jsonrpc":"2.0","id":i,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).lines().count(),
        tools.len()
    );
    let requests = server.finish();
    for r in &requests {
        assert_eq!(
            r["params"]["_caller"],
            json!({"session_id":0,"profile_id":"a".repeat(32)})
        );
    }
    for (r, (_, method, _)) in requests.iter().skip(1).zip(tools) {
        assert_eq!(r["method"], method);
    }
}

#[test]
fn profile_human_output_marks_selected_profile_and_shows_tab_binding() {
    let mock = MockServer::start("profile-summary", 4, |r| {
        let work = json!({"profile_id":"test","name":"Work","auth_source":"oauth","workspace_count":3,"waiting":2});
        let value = match r["method"].as_str().unwrap() {
            "profile.list" => {
                json!({"selected":"test","profiles":[{"profile_id":"default","name":"Default","auth_source":"native"},work]})
            }
            "tab.status" => json!({"session_id":9,"profile_id":"test","auth_source":"api_key"}),
            _ => work,
        };
        json!({"id":r["id"],"ok":true,"result":value})
    });
    for args in [
        &["rusterm", "profile", "list"][..],
        &["rusterm", "profile", "current"],
        &["rusterm", "profile", "select", "Work"],
        &["rusterm", "tab", "status", "9"],
    ] {
        let mut stdout = vec![];
        assert_eq!(
            run_with_io(&s(args), &mock.path, None, &mut stdout, &mut Vec::new()),
            Some(0)
        );
        let text = String::from_utf8(stdout).unwrap();
        if args[1] == "profile" {
            assert!(
                text.contains("* Work (test)  oauth  workspaces=3  waiting=2"),
                "{text}"
            );
            assert!(!text.contains("* Default"));
        } else {
            assert!(
                text.contains("auth_source: api_key") && text.contains("profile_id: test"),
                "{text}"
            );
        }
    }
    mock.finish();
}

#[test]
fn preview_bundle_and_its_private_rusterm_symlink_use_the_same_identity() {
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("profiles-cli-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let exe = dir.join("rusterm-preview");
    let alias = dir.join("rusterm");
    std::fs::copy(env!("CARGO_BIN_EXE_rusterm"), &exe).unwrap();
    symlink(&exe, &alias).unwrap();
    for path in [exe, alias] {
        let result = rusterm_bin::command(&path)
            .args(["--version", "--json"])
            .output()
            .unwrap();
        assert!(result.status.success());
        let info = serde_json::from_slice::<Value>(&result.stdout).unwrap();
        assert_eq!(info["name"], "rusterm");
        assert_eq!(info["instance"], "rusterm-preview");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_tab_is_an_external_client_of_another_instance() {
    let mock = MockServer::start(
        "foreign",
        4,
        |r| json!({"id":r["id"],"ok":true,"result":{"code":0,"tabs":[]}}),
    );
    let run = |owner: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rusterm"))
            .alone()
            .env("RUSTERM_SOCKET", &mock.path)
            .env("RUSTERM_TAB_SOCKET", owner)
            .env("RUSTERM_PROFILE_ID", "default")
            .env("RUSTERM_SESSION_ID", "12")
            .env("RUSTERM_WORKSPACE", "mine")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let other = std::path::Path::new("/tmp/rusterm-another-instance.sock");
    run(other, &["msg", "send", "3", "hello"]);
    run(other, &["tty", "--", "true"]);
    run(&mock.path, &["msg", "send", "3", "hello"]);
    run(&mock.path, &["tty", "--", "true"]);
    let requests = mock.finish();
    for r in &requests[..2] {
        for key in ["_caller", "from_session_id", "caller_workspace", "caller"] {
            assert!(r["params"][key].is_null(), "{key}: {r}");
        }
    }
    for r in &requests[2..] {
        assert_eq!(r["params"]["_caller"]["session_id"], 12);
    }
    assert_eq!(requests[2]["params"]["from_session_id"], 12);
    assert_eq!(requests[2]["params"]["caller_workspace"], "mine");
    assert_eq!(requests[3]["params"]["caller"], 12);
}

#[test]
fn a_missing_home_is_said_in_a_sentence() {
    for command in ["move-in", "move-back"] {
        let done = rusterm_bin::command(env!("CARGO_BIN_EXE_rusterm"))
            .arg(command)
            .env_remove("HOME")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(done.status.code(), Some(1), "{command}");
        assert_eq!(
            String::from_utf8(done.stderr).unwrap(),
            format!("{} {command}: HOME is not set.\n", rusterm::names::CLI)
        );
    }
}

#[test]
fn a_rusterm_started_by_a_test_gets_nothing_of_the_tab_that_runs_the_tests() {
    let mut command = std::process::Command::new("rusterm");
    rusterm_bin::apart(
        &mut command,
        [
            "RUSTERM_TAB_SOCKET",
            "RUSTERM_WORKSPACE",
            "RUSTERM_SOCKET",
            "PATH",
        ]
        .map(std::ffi::OsString::from),
    );
    let envs: Vec<(String, Option<String>)> = command
        .get_envs()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    let value = |name: &str| {
        envs.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(value("RUSTERM_TAB_SOCKET"), Some(None));
    assert_eq!(value("RUSTERM_WORKSPACE"), Some(None));
    for name in ["RUSTERM_SOCKET", "RUSTERM_PTY_SOCKET"] {
        let path = PathBuf::from(value(name).flatten().expect(name));
        let folder = path.parent().unwrap();
        assert!(
            !folder.exists(),
            "{name} is in a folder that exists: {path:?}"
        );
    }
    assert!(value("PATH").is_none(), "PATH is changed by the helper");
}

/// Every start of the built `rusterm` in `tests/` either clears the environment
/// with `alone()` (`tests/support/home.rs`)
/// or goes through the helper, so none gets the variables of the tab around it.
/// It does not see a start by way of a copy or a link. After `alone` a test
/// that uses the control socket has to name one itself.
#[test]
fn every_test_starts_rusterm_apart_from_the_running_app() {
    // The needles are built from pieces, so that this test does not find itself.
    let direct = concat!("Command::new(env!(\"CARGO_BIN_", "EXE_rusterm\"))");
    let binding = concat!("env!(\"CARGO_BIN_", "EXE_rusterm\")");
    let helper = concat!("rusterm_bin::", "command(");
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension() == Some(std::ffi::OsStr::new("rs")))
        .collect();
    files.sort();
    let mut found = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // Names bound to the binary, as in `let bin = env!(...)`.
        let names: Vec<String> = lines
            .iter()
            .filter(|line| line.contains(binding) && line.contains("let "))
            .filter_map(|line| {
                let after = line.split("let ").nth(1)?;
                let after = after.strip_prefix("mut ").unwrap_or(after);
                let name = after
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()?;
                Some(format!("Command::new({name})"))
            })
            .collect();
        let file = path.file_name().unwrap().to_string_lossy();
        for (i, line) in lines.iter().enumerate() {
            let starts = line.contains(direct) || names.iter().any(|n| line.contains(n.as_str()));
            let uses_helper = line.contains(helper);
            if !starts && !uses_helper {
                continue;
            }
            // The statement and the 12 lines after it.
            let window = lines[i..lines.len().min(i + 13)].join("\n");
            let clears = window.contains(".alone()");
            if starts && !clears {
                found.push(format!("{file}:{}", i + 1));
            }
            if uses_helper && clears {
                found.push(format!("{file}:{} (helper, then alone)", i + 1));
            }
        }
    }
    assert!(
        found.is_empty(),
        "starts that inherit RUSTERM_*: {found:#?}"
    );
}
