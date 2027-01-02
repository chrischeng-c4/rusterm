//! Step 2a of #561: finding a tab by short name (rule 12).

mod support;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusterm::control::send_request;
use rusterm::Launch;
use serde_json::{json, Value};
use support::home::Alone;
use support::{sh, Scratch, PATIENCE};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

static SOCK_SEQ: AtomicU64 = AtomicU64::new(0);

struct ControlWin {
    harness: Harness,
    socket: PathBuf,
    _dir: Scratch,
}

impl ControlWin {
    fn open(tag: &str, file: Option<PathBuf>) -> Self {
        let dir = Scratch::new(tag);
        let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!("/tmp/rt-ft-{tag}-{}-{n}.sock", std::process::id()));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(1000., 700., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    Ok(Launch {
                        options: sh("echo ready; exec cat"),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                file,
                sock_for_app,
            )
        });
        let mut win = Self {
            harness,
            socket,
            _dir: dir,
        };
        win.harness.draw();
        win
    }

    fn rpc_raw(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let sock = self.socket.clone();
        let method_owned = method.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(send_request(&sock, &method_owned, params));
        });
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Ok(res) = rx.try_recv() {
                return res;
            }
            assert!(Instant::now() < deadline, "rpc {method} timed out");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.rpc_raw(method, params)
            .unwrap_or_else(|e| panic!("{method} failed: {e}"))
    }

    fn run_cli_raw(
        &mut self,
        args: &[&str],
        envs: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> std::process::Output {
        let sock = self.socket.clone();
        let args_owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let envs_owned: Vec<(String, String)> = envs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let input = stdin_bytes.map(|b| b.to_vec());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
            cmd.alone();
            cmd.args(&args_owned)
                .env("RUSTERM_SOCKET", &sock)
                .env("PATH", "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin");
            if input.is_some() {
                cmd.stdin(Stdio::piped());
            }
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            for (k, v) in envs_owned {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().expect("spawn rusterm cli");
            if let Some(bytes) = input {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(&bytes)
                    .expect("write stdin");
            }
            let _ = tx.send(child.wait_with_output());
        });
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Ok(res) = rx.try_recv() {
                return res.expect("run rusterm cli");
            }
            assert!(Instant::now() < deadline, "cli {args:?} timed out");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        }
    }

    fn run_cli(&mut self, args: &[&str], envs: &[(&str, &str)]) -> Value {
        let out = self.run_cli_raw(args, envs, None);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "cli {args:?} failed ({}):\nstdout={stdout}\nstderr={stderr}",
            out.status
        );
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("cli {args:?} invalid json ({e}): {stdout}"))
    }

    fn mcp_call(&mut self, tool: &str, arguments: Value, envs: &[(&str, &str)]) -> Value {
        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }
        });
        let call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        let stdin_data = format!("{init}\n{call}\n");
        let out = self.run_cli_raw(&["mcp"], envs, Some(stdin_data.as_bytes()));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "mcp {tool} failed ({}):\nstdout={stdout}\nstderr={stderr}",
            out.status
        );
        let line = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["id"] == 2)
            .unwrap_or_else(|| panic!("no mcp response for id=2 in:\n{stdout}"));
        line["result"].clone()
    }

    fn caller_env(&self, sid: u64, ws: &str) -> Vec<(&'static str, String)> {
        vec![
            ("RUSTERM_TAB_SOCKET", self.socket.to_string_lossy().into()),
            ("RUSTERM_SESSION_ID", sid.to_string()),
            ("RUSTERM_PROFILE_ID", "default".to_owned()),
            ("RUSTERM_WORKSPACE", ws.to_owned()),
        ]
    }
}

fn env_refs<'a>(owned: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
    owned.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

fn open_tab(win: &mut ControlWin, ws: &str, cwd: &Path, name: Option<&str>) -> Value {
    let mut params = json!({ "workspace": ws, "cwd": cwd });
    if let Some(name) = name {
        params["session_name"] = json!(name);
    }
    win.rpc("tab.open", params)
}

#[test]
fn short_name_finds_prefixed_tab_in_own_workspace_and_never_crosses() {
    let dir = Scratch::new("ft-own-ws");
    let f_rusterm = dir.folder("rusterm-dir");
    let f_notes = dir.folder("notes-dir");
    let f_only_folder = dir.folder("only-folder");
    let mut win = ControlWin::open("ft-own-ws", None);

    win.rpc(
        "workspace.create",
        json!({ "name": "rusterm", "folder": f_rusterm }),
    );
    let caller = open_tab(&mut win, "rusterm", &f_rusterm, Some("rusterm:console"));
    let caller_sid = caller["session_id"].as_u64().unwrap();
    let r_rev = open_tab(&mut win, "rusterm", &f_rusterm, Some("rusterm:reviewer"));
    let r_rev_sid = r_rev["session_id"].as_u64().unwrap();

    win.rpc(
        "workspace.create",
        json!({ "name": "notes", "folder": f_notes }),
    );
    let d_rev = open_tab(&mut win, "notes", &f_notes, Some("notes:reviewer"));
    let d_rev_sid = d_rev["session_id"].as_u64().unwrap();
    let d_only = open_tab(&mut win, "notes", &f_notes, Some("notes:only-notes"));
    let d_only_sid = d_only["session_id"].as_u64().unwrap();
    let d_folder = open_tab(&mut win, "notes", &f_only_folder, None);
    let d_folder_sid = d_folder["session_id"].as_u64().unwrap();

    let caller_env = win.caller_env(caller_sid, "rusterm");
    let envs = env_refs(&caller_env);

    // `tab wait` finds rusterm:reviewer by short name (not notes:reviewer).
    let waited = win.run_cli(&["tab", "wait", "reviewer", "--json"], &envs);
    assert_eq!(waited["session_id"], r_rev_sid);

    // `tab send` finds rusterm:reviewer.
    let sent = win.run_cli(
        &[
            "tab",
            "send",
            "reviewer",
            "ping-tab",
            "--no-enter",
            "--json",
        ],
        &envs,
    );
    assert_eq!(sent["session_id"], r_rev_sid);

    // `msg send` finds rusterm:reviewer.
    let msg = win.run_cli(&["msg", "send", "reviewer", "hello", "--json"], &envs);
    assert_eq!(msg["deliveries"][0]["session_id"], r_rev_sid);

    // MCP `rusterm_wait_session` and `rusterm_send_message` without `caller_workspace`
    // derive the workspace from `_caller` and find rusterm:reviewer.
    let mcp_wait = win.mcp_call(
        "rusterm_wait_session",
        json!({ "target": "reviewer" }),
        &envs,
    );
    assert_eq!(mcp_wait["isError"], false, "{mcp_wait}");
    let mcp_wait_body: Value =
        serde_json::from_str(mcp_wait["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp_wait_body["session_id"], r_rev_sid);

    let mcp_msg = win.mcp_call(
        "rusterm_send_message",
        json!({ "to": "reviewer", "message": "via-mcp" }),
        &envs,
    );
    assert_eq!(mcp_msg["isError"], false, "{mcp_msg}");
    let mcp_msg_body: Value =
        serde_json::from_str(mcp_msg["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp_msg_body["deliveries"][0]["session_id"], r_rev_sid);

    // Name only in `notes` must NOT match from `rusterm`, and error must name notes:only-notes (#id).
    let err_only = win.run_cli_raw(
        &["msg", "send", "only-notes", "should-not-send"],
        &envs,
        None,
    );
    assert!(!err_only.status.success());
    let stderr_only = String::from_utf8_lossy(&err_only.stderr);
    assert!(
        stderr_only.contains("notes:only-notes") && stderr_only.contains(&format!("#{d_only_sid}")),
        "expected hint naming notes:only-notes (#{d_only_sid}), got: {stderr_only}"
    );

    // Folder only in `notes` must NOT match from `rusterm`, and error must name notes:only-folder (#id).
    let err_folder = win.run_cli_raw(
        &["tab", "send", "only-folder", "should-not-send"],
        &envs,
        None,
    );
    assert!(!err_folder.status.success());
    let stderr_folder = String::from_utf8_lossy(&err_folder.stderr);
    assert!(
        stderr_folder.contains("notes:only-folder")
            && stderr_folder.contains(&format!("#{d_folder_sid}")),
        "expected hint naming notes:only-folder (#{d_folder_sid}), got: {stderr_folder}"
    );

    // Confirm neither cross-workspace tab received any text.
    let history = win.rpc("msg.history", json!({ "limit": 50 }));
    let sent_to_d_only = history["messages"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .any(|m| m["session_id"] == d_only_sid || m["to"] == "only-notes");
    assert!(!sent_to_d_only, "only-notes received text: {history}");
    let folder_screen = win.rpc(
        "tab.read",
        json!({ "session_id": d_folder_sid, "lines": 20 }),
    );
    assert!(
        !folder_screen["text"]
            .as_str()
            .unwrap_or("")
            .contains("should-not-send"),
        "only-folder received text: {folder_screen}"
    );

    // Whole name `notes:reviewer` still explicitly reaches `notes`.
    let explicit = win.run_cli(&["tab", "wait", "notes:reviewer", "--json"], &envs);
    assert_eq!(explicit["session_id"], d_rev_sid);

    // `tab rename` and `tab close` use short name in caller's workspace.
    let renamed = win.run_cli(
        &["tab", "rename", "reviewer", "rusterm:rev2", "--json"],
        &envs,
    );
    assert_eq!(renamed["session_id"], r_rev_sid);
    let closed = win.run_cli(&["tab", "close", "rev2", "--force", "--json"], &envs);
    assert_eq!(closed["session_id"], r_rev_sid);
}

#[test]
fn renamed_workspace_caller_finds_short_name_in_current_workspace() {
    let dir = Scratch::new("ft-renamed");
    let f_a = dir.folder("dir-a");
    let f_b = dir.folder("dir-b");
    let mut win = ControlWin::open("ft-renamed", None);

    win.rpc(
        "workspace.create",
        json!({ "name": "alpha", "folder": f_a }),
    );
    let caller = open_tab(&mut win, "alpha", &f_a, Some("alpha:console"));
    let caller_sid = caller["session_id"].as_u64().unwrap();
    let beta_rev = open_tab(&mut win, "alpha", &f_a, Some("beta:reviewer"));
    let beta_rev_sid = beta_rev["session_id"].as_u64().unwrap();

    // Rename alpha -> beta, then create a new alpha with its own alpha:reviewer.
    win.rpc(
        "workspace.update",
        json!({ "workspace": "alpha", "name": "beta" }),
    );
    win.rpc(
        "workspace.create",
        json!({ "name": "alpha", "folder": f_b }),
    );
    let _alpha_rev = open_tab(&mut win, "alpha", &f_b, Some("alpha:reviewer"));

    // Caller still has stale RUSTERM_WORKSPACE=alpha in env.
    let caller_env = win.caller_env(caller_sid, "alpha");
    let envs = env_refs(&caller_env);
    let found = win.run_cli(&["tab", "wait", "reviewer", "--json"], &envs);
    assert_eq!(found["session_id"], beta_rev_sid);

    // Even if MCP explicitly passes stale `caller_workspace: "alpha"`, `_caller` wins.
    let mcp_wait = win.mcp_call(
        "rusterm_wait_session",
        json!({ "target": "reviewer", "caller_workspace": "alpha" }),
        &envs,
    );
    assert_eq!(mcp_wait["isError"], false, "{mcp_wait}");
    let body: Value =
        serde_json::from_str(mcp_wait["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["session_id"], beta_rev_sid);
}

#[test]
fn external_short_name_handles_one_two_and_none() {
    let dir = Scratch::new("ft-external");
    let f_a = dir.folder("ext-a");
    let f_b = dir.folder("ext-b");
    let mut win = ControlWin::open("ft-external", None);

    win.rpc("workspace.create", json!({ "name": "ws1", "folder": f_a }));
    let solo = open_tab(&mut win, "ws1", &f_a, Some("ws1:solo"));
    let solo_sid = solo["session_id"].as_u64().unwrap();
    let s1 = open_tab(&mut win, "ws1", &f_a, Some("ws1:shared"));
    let s1_sid = s1["session_id"].as_u64().unwrap();

    win.rpc("workspace.create", json!({ "name": "ws2", "folder": f_b }));
    let s2 = open_tab(&mut win, "ws2", &f_b, Some("ws2:shared"));
    let s2_sid = s2["session_id"].as_u64().unwrap();

    // One match -> works from outside.
    let one = win.run_cli(&["tab", "wait", "solo", "--json"], &[]);
    assert_eq!(one["session_id"], solo_sid);

    // Two matches -> ambiguous_target listing both.
    let two = win.run_cli_raw(&["tab", "wait", "shared", "--json"], &[], None);
    assert!(!two.status.success());
    let stderr_two = String::from_utf8_lossy(&two.stderr);
    assert!(
        stderr_two.contains("ambiguous_target")
            && stderr_two.contains(&format!("#{s1_sid}"))
            && stderr_two.contains(&format!("#{s2_sid}")),
        "expected ambiguous_target with #{s1_sid} and #{s2_sid}, got: {stderr_two}"
    );

    // No match -> error.
    let none = win.run_cli_raw(&["tab", "wait", "missing", "--json"], &[], None);
    assert!(!none.status.success());
}

#[test]
fn ask_to_uses_shared_lookup_and_accepts_only_own_live_console() {
    let dir = Scratch::new("ft-ask-to");
    let f_r = dir.folder("ask-r");
    let f_d = dir.folder("ask-d");
    let mut win = ControlWin::open("ft-ask-to", None);

    win.rpc(
        "workspace.create",
        json!({ "name": "rusterm", "folder": f_r }),
    );
    let r_console = open_tab(&mut win, "rusterm", &f_r, Some("rusterm:console"));
    let r_console_sid = r_console["session_id"].as_u64().unwrap();
    let r_console_id = win.rpc("tab.status", json!({ "session_id": r_console_sid }))["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let r_worker = open_tab(&mut win, "rusterm", &f_r, Some("rusterm:worker"));
    let r_worker_sid = r_worker["session_id"].as_u64().unwrap();

    win.rpc(
        "workspace.create",
        json!({ "name": "notes", "folder": f_d }),
    );
    let d_console = open_tab(&mut win, "notes", &f_d, Some("notes:console"));
    let d_console_sid = d_console["session_id"].as_u64().unwrap();

    // Designate rusterm:console as the workspace console.
    let worker_env = win.caller_env(r_worker_sid, "rusterm");
    let envs = env_refs(&worker_env);
    let q = json!({
        "questions": [{
            "name": "Q",
            "question": "Pick one?",
            "multiple": false,
            "options": [{ "label": "A" }, { "label": "B" }]
        }]
    })
    .to_string();

    // Invalid targets are refused immediately without waiting.
    for bad in [
        "worker".to_owned(),
        "notes:console".to_owned(),
        d_console_sid.to_string(),
    ] {
        let out = win.run_cli_raw(
            &["ask", "--to", &bad, "--timeout", "1"],
            &envs,
            Some(q.as_bytes()),
        );
        assert!(!out.status.success(), "expected --to {bad} to fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("not this workspace's live console") || stderr.contains("not found"),
            "unexpected error for --to {bad}: {stderr}"
        );
    }

    // Valid console targets (short, whole, number, uuid) are accepted and time out with exit 0.
    for good in [
        "console".to_owned(),
        "rusterm:console".to_owned(),
        r_console_sid.to_string(),
        r_console_id,
    ] {
        let out = win.run_cli_raw(
            &["ask", "--to", &good, "--timeout", "1"],
            &envs,
            Some(q.as_bytes()),
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "valid --to {good} failed ({}): stdout={stdout} stderr={stderr}",
            out.status
        );
        let answer: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("valid --to {good} invalid json ({e}): {stdout}"));
        assert_eq!(
            answer["result"], "not_answered",
            "valid --to {good} unexpected result: {answer}"
        );
        assert_eq!(
            answer["reason"], "timeout",
            "valid --to {good} unexpected reason: {answer}"
        );
    }
}

#[test]
fn not_started_tab_found_by_case_insensitive_short_name() {
    let dir = Scratch::new("ft-not-started");
    let saved_file = dir.0.join("workspaces.json");
    let folder = dir.folder("sleepy-dir");
    let tab_uuid = "11111111-2222-3333-4444-555555555555";
    fs::write(
        &saved_file,
        serde_json::to_vec(&json!({
            "version": 1,
            "selected": 0,
            "workspace_sort": "manual",
            "workspaces": [{
                "name": "rusterm",
                "folder": folder,
                "selected": 1,
                "tabs": [
                    {
                        "tab_id": tab_uuid,
                        "folder": folder,
                        "session_name": "rusterm:Sleeping",
                        "claude_session_id": "22222222-3333-4444-5555-666666666666"
                    },
                    {
                        "tab_id": "99999999-2222-3333-4444-555555555555",
                        "folder": folder,
                        "session_name": "rusterm:Active"
                    }
                ]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut win = ControlWin::open("ft-not-started", Some(saved_file));
    let st = win.rpc("tab.status", json!({ "target": "sleeping" }));
    assert_eq!(st["tab_id"], tab_uuid);
    assert_eq!(st["status"], "not_started");
}

#[test]
fn duplicate_workspace_caller_does_not_reach_other_dup_workspace() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Scratch::new("ft-dup-ws");
    let ro_dir = dir.0.join("ro");
    fs::create_dir_all(&ro_dir).unwrap();
    let saved_file = ro_dir.join("workspaces.json");
    let f_one = dir.folder("dup-one");
    let f_two = dir.folder("dup-two");
    let caller_uuid = "aaaa1111-2222-3333-4444-555555555555";
    let rev_uuid = "bbbb1111-2222-3333-4444-555555555555";
    fs::write(
        &saved_file,
        serde_json::to_vec(&json!({
            "version": 1,
            "selected": 0,
            "workspace_sort": "manual",
            "workspaces": [
                {
                    "name": "dup",
                    "folder": f_one,
                    "selected": 0,
                    "tabs": [{
                        "tab_id": caller_uuid,
                        "folder": f_one,
                        "session_name": "dup:console"
                    }]
                },
                {
                    "name": "dup",
                    "folder": f_two,
                    "selected": 0,
                    "tabs": [{
                        "tab_id": rev_uuid,
                        "folder": f_two,
                        "session_name": "dup:reviewer"
                    }]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // Make folder read-only so first-start repair keeps both `dup` workspaces.
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
    struct RestorePerm(PathBuf);
    impl Drop for RestorePerm {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let _restore = RestorePerm(ro_dir);

    let mut win = ControlWin::open("ft-dup-ws", Some(saved_file));
    // Confirm both workspaces stayed named `dup`.
    let listed = win.rpc("workspace.list", json!({}));
    assert_eq!(listed["workspaces"][0]["name"], "dup");
    assert_eq!(listed["workspaces"][1]["name"], "dup");

    let caller_sid = win.rpc("tab.status", json!({ "session_id": caller_uuid }))["session_id"]
        .as_u64()
        .unwrap();
    // Start the second workspace's tab so we can verify no text arrives in its PTY.
    let started = win.rpc("tab.focus", json!({ "session_id": rev_uuid }));
    let rev_sid = started["session_id"].as_u64().unwrap();

    let caller_env = win.caller_env(caller_sid, "dup");
    let envs = env_refs(&caller_env);

    let wait_out = win.run_cli_raw(&["tab", "wait", "reviewer", "--json"], &envs, None);
    assert!(
        !wait_out.status.success(),
        "tab wait reviewer from dup[0] must not find dup[1]'s reviewer: stdout={}",
        String::from_utf8_lossy(&wait_out.stdout)
    );

    let msg_out = win.run_cli_raw(
        &["msg", "send", "reviewer", "must-not-arrive", "--json"],
        &envs,
        None,
    );
    assert!(
        !msg_out.status.success(),
        "msg send reviewer from dup[0] must fail: stdout={}",
        String::from_utf8_lossy(&msg_out.stdout)
    );

    let screen = win.rpc("tab.read", json!({ "session_id": rev_sid, "lines": 20 }));
    assert!(
        !screen["text"]
            .as_str()
            .unwrap_or("")
            .contains("must-not-arrive"),
        "dup[1]'s reviewer received text: {screen}"
    );
}

#[test]
fn legacy_cross_workspace_hint_names_real_selector_not_folder_collision() {
    let dir = Scratch::new("ft-legacy-hint");
    let f_r = dir.folder("r-dir");
    let f_assets = dir.folder("assets");
    let f_legacy = dir.folder("legacy");
    let mut win = ControlWin::open("ft-legacy-hint", None);

    win.rpc(
        "workspace.create",
        json!({ "name": "rusterm", "folder": f_r }),
    );
    let caller = open_tab(&mut win, "rusterm", &f_r, Some("rusterm:console"));
    let caller_sid = caller["session_id"].as_u64().unwrap();

    win.rpc(
        "workspace.create",
        json!({ "name": "notes", "folder": f_assets }),
    );
    let tab_a = open_tab(&mut win, "notes", &f_assets, Some("legacy"));
    let tab_a_sid = tab_a["session_id"].as_u64().unwrap();
    let _tab_b = open_tab(&mut win, "notes", &f_legacy, None);

    let caller_env = win.caller_env(caller_sid, "rusterm");
    let envs = env_refs(&caller_env);
    let out = win.run_cli_raw(&["tab", "wait", "assets", "--json"], &envs, None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("legacy (workspace 'notes', #{tab_a_sid})"))
            && !stderr.contains(&format!("notes:legacy (#{tab_a_sid})")),
        "hint must show real legacy name without synthesizing notes:legacy, got: {stderr}"
    );

    // Following the hinted selector `legacy` resolves back to tab A, NOT tab B.
    let resolved = win.run_cli(&["tab", "wait", "legacy", "--json"], &envs);
    assert_eq!(resolved["session_id"], tab_a_sid);
}
