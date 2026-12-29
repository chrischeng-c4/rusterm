//! End-to-end RED tests for real CLI (`mail`) and MCP (`rusterm_mail_*`) entry
//! points wired through `rusterm::live_app_with_control` and independent tab PTYs (#502).
//!
//! Isolation rules:
//! - Uses `tests/support/home.rs` (`Alone::alone()`) and atomic `0700` temp dirs.
//! - Uses a real in-process app + control socket + two synthetic `/bin/sh` PTY tabs.
//! - Runs the compiled `rusterm` binary inside each tab's own PTY session via a
//!   private side-channel directory (never spoofing tab identity from controller env,
//!   never spawning real agents, never opening a window).

#[path = "support/home.rs"]
mod home;
#[path = "support/rusterm_bin.rs"]
mod rusterm_bin;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::control::send_request;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const RUST_BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const PATIENCE: Duration = Duration::from_secs(15);

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = home::home();
        for _ in 0..1000 {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("mb-wire-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .expect("chmod 0700 temp dir");
                    return Self(dir);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn sub_private(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).expect("mkdir private sub");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 0700 sub");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

struct TabSideChannel {
    dir: PathBuf,
    seq: u64,
}

struct CmdResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

impl TabSideChannel {
    fn new(root: &TempDir, name: &str) -> Self {
        let dir = root.sub_private(name);
        Self { dir, seq: 0 }
    }

    /// Fixed `/bin/sh` loop that stays inside the tab's own PTY session,
    /// executes commands submitted via `cmd.<seq>`, feeds `stdin.<seq>`,
    /// and atomically publishes `status.<seq>`.
    fn script(&self) -> String {
        let dir = self.dir.to_string_lossy();
        format!(
            "echo ready > '{dir}/ready'; \
             while true; do \
               if [ -f '{dir}/quit' ]; then exit 0; fi; \
               if [ -f '{dir}/next' ]; then \
                 seq=$(cat '{dir}/next'); \
                 rm -f '{dir}/next'; \
                 sh '{dir}/cmd.'\"$seq\" < '{dir}/stdin.'\"$seq\" > '{dir}/stdout.'\"$seq\" 2> '{dir}/stderr.'\"$seq\"; \
                 rc=$?; \
                 printf '%s' \"$rc\" > '{dir}/status.'\"$seq\".tmp; \
                 mv '{dir}/status.'\"$seq\".tmp '{dir}/status.'\"$seq\"; \
               fi; \
               sleep 0.02; \
             done"
        )
    }

    fn run_in_tab(
        &mut self,
        win: &mut ControlWindow,
        shell_cmd: &str,
        stdin_bytes: &[u8],
    ) -> CmdResult {
        self.seq += 1;
        let seq = self.seq;
        let cmd_path = self.dir.join(format!("cmd.{seq}"));
        let stdin_path = self.dir.join(format!("stdin.{seq}"));
        let stdout_path = self.dir.join(format!("stdout.{seq}"));
        let stderr_path = self.dir.join(format!("stderr.{seq}"));
        let status_path = self.dir.join(format!("status.{seq}"));
        let next_tmp = self.dir.join("next.tmp");
        let next_path = self.dir.join("next");

        fs::write(&cmd_path, shell_cmd).expect("write tab cmd");
        fs::write(&stdin_path, stdin_bytes).expect("write tab stdin");
        fs::write(&next_tmp, seq.to_string()).expect("write next.tmp");
        fs::rename(&next_tmp, &next_path).expect("publish next");

        let deadline = Instant::now() + PATIENCE;
        while !status_path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for tab command {seq} in {}",
                self.dir.display()
            );
            win.harness.take_wake(Duration::from_millis(20));
        }
        let code_str = fs::read_to_string(&status_path).expect("read status");
        let exit_code = code_str.trim().parse::<i32>().expect("parse exit code");
        let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
        let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
        CmdResult {
            exit_code,
            stdout,
            stderr,
        }
    }

    fn stop(&self) {
        let _ = fs::write(self.dir.join("quit"), "1");
    }
}

/// Short private `0700` directory under `/tmp` created atomically so the Unix
/// domain control socket stays well within macOS `SUN_LEN` (104 bytes).
struct SocketDir(PathBuf);

impl SocketDir {
    fn new() -> Self {
        for _ in 0..1000 {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/rmw-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .expect("chmod 0700 socket dir");
                    return Self(dir);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique socket dir attempts");
    }

    fn socket_path(&self) -> PathBuf {
        self.0.join("c.sock")
    }

    fn daemon_socket_path(&self) -> PathBuf {
        self.0.join("d.sock")
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

struct ControlWindow {
    harness: Harness,
    socket: PathBuf,
    _socket_dir: SocketDir,
}

impl ControlWindow {
    fn open(_temp: &TempDir, store_file: Option<PathBuf>) -> Self {
        let socket_dir = SocketDir::new();
        let socket = socket_dir.socket_path();
        let sock_for_app = socket.clone();
        let mut harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    opts.alone();
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                store_file,
                sock_for_app,
            )
        });
        harness.draw();
        let deadline = Instant::now() + PATIENCE;
        while !socket.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for control socket {}",
                socket.display()
            );
            harness.take_wake(Duration::from_millis(10));
        }
        Self {
            harness,
            socket,
            _socket_dir: socket_dir,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let sock = self.socket.clone();
        let method_for_thread = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let res = send_request(&sock, &method_for_thread, params);
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Ok(res) = rx.try_recv() {
                return res;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for control RPC {method}"
            );
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn rpc_ok(&mut self, method: &str, params: Value) -> Value {
        self.rpc(method, params)
            .unwrap_or_else(|err| panic!("RPC {method} failed: {err}"))
    }

    fn wait_file(&mut self, path: &Path) {
        let deadline = Instant::now() + PATIENCE;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            self.harness.take_wake(Duration::from_millis(20));
        }
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn assert_tabs_unchanged(before: &Value, after: &Value) {
    let before_tabs = before["tabs"].as_array().expect("before tabs array");
    let after_tabs = after["tabs"].as_array().expect("after tabs array");
    assert_eq!(
        before_tabs.len(),
        after_tabs.len(),
        "tab count changed: before={before} after={after}"
    );
    let active_of = |tabs: &[Value]| -> Vec<(Option<String>, Option<u64>)> {
        tabs.iter()
            .filter(|t| t["active"].as_bool() == Some(true))
            .map(|t| {
                (
                    t["tab_id"].as_str().map(str::to_owned),
                    t["session_id"].as_u64(),
                )
            })
            .collect()
    };
    let active_before = active_of(before_tabs);
    let active_after = active_of(after_tabs);
    assert!(
        !active_before.is_empty(),
        "expected an active tab in tab.list before mail op: {before}"
    );
    assert_eq!(
        active_before, active_after,
        "active tab changed during mail op: before={active_before:?} after={active_after:?}"
    );
}

fn wait_child_pumping(
    win: &mut ControlWindow,
    child: std::process::Child,
    label: &str,
) -> std::process::Output {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Ok(res) = rx.try_recv() {
            return res.unwrap_or_else(|e| panic!("{label} wait_with_output failed: {e}"));
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label} while pumping UI wakes"
        );
        win.harness.take_wake(Duration::from_millis(10));
    }
}

fn lookup_tab_id(win: &mut ControlWindow, session_id: u64) -> String {
    let list = win.rpc_ok("tab.list", json!({}));
    let tabs = list["tabs"].as_array().expect("tab.list tabs array");
    let found = tabs
        .iter()
        .find(|t| t["session_id"].as_u64() == Some(session_id))
        .unwrap_or_else(|| panic!("session {session_id} not found in tab.list: {list}"));
    found["tab_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no tab_id for session {session_id}: {found}"))
        .to_owned()
}

fn open_two_synthetic_tabs(
    win: &mut ControlWindow,
    temp: &TempDir,
) -> ((u64, String, TabSideChannel), (u64, String, TabSideChannel)) {
    let ch_a = TabSideChannel::new(temp, "tab-a");
    let ch_b = TabSideChannel::new(temp, "tab-b");
    let work_a = temp.sub_private("work-a");
    let work_b = temp.sub_private("work-b");

    let tab_a = win.rpc_ok(
        "tab.open",
        json!({ "cwd": work_a.to_string_lossy(), "name": "tab-a" }),
    );
    let sid_a = tab_a["session_id"].as_u64().expect("tab_a session_id");
    let id_a = lookup_tab_id(win, sid_a);

    let tab_b = win.rpc_ok(
        "tab.open",
        json!({ "cwd": work_b.to_string_lossy(), "name": "tab-b" }),
    );
    let sid_b = tab_b["session_id"].as_u64().expect("tab_b session_id");
    let id_b = lookup_tab_id(win, sid_b);

    // Start the isolated side-channel loop inside each tab's own PTY session.
    win.rpc_ok(
        "tab.send",
        json!({ "session_id": sid_a, "text": format!("{}\n", ch_a.script()) }),
    );
    win.rpc_ok(
        "tab.send",
        json!({ "session_id": sid_b, "text": format!("{}\n", ch_b.script()) }),
    );
    win.wait_file(&ch_a.dir.join("ready"));
    win.wait_file(&ch_b.dir.join("ready"));

    ((sid_a, id_a, ch_a), (sid_b, id_b, ch_b))
}

#[test]
fn tab_a_cli_send_and_tab_b_mcp_list_read_show_route_through_real_server() {
    let temp = TempDir::new("send-mcp");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((_sid_a, _id_a, mut ch_a), (_sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);

    let tabs_before = win.rpc_ok("tab.list", json!({}));
    let canary = "E2E_WIRE_CANARY_4102";

    // Tab A sends mail to Tab B using the real CLI binary inside Tab A's PTY.
    let send_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key e2e-send-1 --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let send_res = ch_a.run_in_tab(&mut win, &send_cmd, canary.as_bytes());
    assert_eq!(
        send_res.exit_code, 0,
        "Tab A CLI mail send must succeed; stdout='{}' stderr='{}'",
        send_res.stdout, send_res.stderr
    );
    assert!(!send_res.stdout.contains(canary), "send stdout leaked body");
    assert!(!send_res.stderr.contains(canary), "send stderr leaked body");
    let send_json: Value = serde_json::from_str(send_res.stdout.trim()).expect("send JSON");
    let message_id = send_json["message_id"]
        .as_str()
        .expect("send returned message_id")
        .to_owned();

    // Tab B runs the real MCP stdio binary inside Tab B's PTY.
    let mcp_cmd = format!(
        "RUSTERM_SOCKET={} {} mcp",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let mcp_input = format!(
        "{}\n{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rusterm_mail_list","arguments":{"limit":10}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rusterm_mail_read","arguments":{"limit":10,"key":"e2e-read-1"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rusterm_mail_show","arguments":{"message_id":message_id}}}),
    );
    let mcp_res = ch_b.run_in_tab(&mut win, &mcp_cmd, mcp_input.as_bytes());
    assert_eq!(
        mcp_res.exit_code, 0,
        "Tab B MCP stdio must exit 0; stderr='{}'",
        mcp_res.stderr
    );
    let lines: Vec<Value> = mcp_res
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid MCP JSON-RPC line"))
        .collect();
    assert_eq!(lines.len(), 4, "expected 4 MCP responses, got {lines:?}");

    let tools = lines[0]["result"]["tools"]
        .as_array()
        .expect("tools/list array");
    for expected in [
        "rusterm_mail_send",
        "rusterm_mail_list",
        "rusterm_mail_read",
        "rusterm_mail_show",
        "rusterm_mail_status",
        "rusterm_mail_reply",
        "rusterm_mail_withdraw",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "MCP tools/list missing {expected}"
        );
    }

    assert_ne!(
        lines[1]["result"]["isError"], true,
        "list failed: {}",
        lines[1]
    );
    let list_text = lines[1]["result"]["content"][0]["text"]
        .as_str()
        .expect("list text");
    assert!(!list_text.contains(canary), "MCP list leaked body");

    assert_ne!(
        lines[2]["result"]["isError"], true,
        "read failed: {}",
        lines[2]
    );
    let read_text = lines[2]["result"]["content"][0]["text"]
        .as_str()
        .expect("read text");
    assert!(read_text.contains(canary), "MCP read missing letter body");

    assert_ne!(
        lines[3]["result"]["isError"], true,
        "show failed: {}",
        lines[3]
    );
    let show_text = lines[3]["result"]["content"][0]["text"]
        .as_str()
        .expect("show text");
    assert!(show_text.contains(canary), "MCP show missing letter body");

    // Verify no extra tabs were created and the active tab did not shift.
    let tabs_after = win.rpc_ok("tab.list", json!({}));
    assert_tabs_unchanged(&tabs_before, &tabs_after);

    ch_a.stop();
    ch_b.stop();
}

fn is_caller_rejection_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    let is_unimplemented = lower.contains("unknown argument")
        || lower.contains("unknown subcommand")
        || lower.contains("unknown method")
        || lower.contains("unknown tool")
        || lower.contains("not implemented");
    if is_unimplemented {
        return false;
    }
    lower.contains("forbidden")
        || lower.contains("caller")
        || lower.contains("identity")
        || lower.contains("peer")
        || lower.contains("verified")
        || lower.contains("untrusted")
        || lower.contains("not allowed")
}

#[test]
fn tab_b_mcp_stdio_lists_seven_mail_tools_and_accepts_verified_tab_call() {
    let temp = TempDir::new("mcp-independent");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((_sid_a, _id_a, ch_a), (_sid_b, _id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);

    let tabs_before = win.rpc_ok("tab.list", json!({}));

    let mcp_cmd = format!(
        "RUSTERM_SOCKET={} {} mcp",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let mcp_input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rusterm_mail_list","arguments":{"limit":10}}}),
    );
    let mcp_res = ch_b.run_in_tab(&mut win, &mcp_cmd, mcp_input.as_bytes());
    assert_eq!(
        mcp_res.exit_code, 0,
        "Tab B MCP stdio must exit 0; stderr='{}'",
        mcp_res.stderr
    );
    let lines: Vec<Value> = mcp_res
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid MCP JSON-RPC line"))
        .collect();
    assert_eq!(lines.len(), 2, "expected 2 MCP responses, got {lines:?}");

    let tools = lines[0]["result"]["tools"]
        .as_array()
        .expect("tools/list array");
    for expected in [
        "rusterm_mail_send",
        "rusterm_mail_list",
        "rusterm_mail_read",
        "rusterm_mail_show",
        "rusterm_mail_status",
        "rusterm_mail_reply",
        "rusterm_mail_withdraw",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "MCP tools/list missing {expected}"
        );
    }

    assert_ne!(
        lines[1]["result"]["isError"], true,
        "verified Tab B rusterm_mail_list call must succeed: {}",
        lines[1]
    );
    let list_payload = lines[1]["result"]["content"][0]["text"]
        .as_str()
        .expect("list response text");
    let parsed: Value = serde_json::from_str(list_payload).expect("valid list JSON payload");
    assert!(
        parsed.is_object(),
        "expected structured mail list response, got {parsed}"
    );

    let tabs_after = win.rpc_ok("tab.list", json!({}));
    assert_tabs_unchanged(&tabs_before, &tabs_after);

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn controller_self_claimed_caller_id_cannot_send_or_read_mail() {
    let temp = TempDir::new("spoof-reject");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((sid_a, id_a, mut ch_a), (_sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);

    // Controller runs the CLI binary OUTSIDE both tabs' PTY sessions while spoofing
    // Tab A's tab_id and session_id in environment variables.
    let mut spoof_cli = rusterm_bin::command(RUST_BIN);
    spoof_cli
        .env("RUSTERM_SOCKET", &win.socket)
        .env("RUSTERM_TAB_ID", &id_a)
        .env("RUSTERM_SESSION_ID", sid_a.to_string())
        .args(["mail", "send", &id_b, "--json"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = spoof_cli.spawn().expect("spawn spoof CLI");
    use std::io::Write;
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(b"spoofed-from-controller")
        .expect("write spoof body");
    let out = wait_child_pumping(&mut win, child, "spoofed CLI mail send");
    let cli_stdout = String::from_utf8_lossy(&out.stdout);
    let cli_stderr = String::from_utf8_lossy(&out.stderr);
    let cli_combined = format!("{cli_stdout}\n{cli_stderr}");
    assert!(
        !out.status.success() && is_caller_rejection_message(&cli_combined),
        "controller-spoofed CLI mail send must fail with identifiable Forbidden/caller rejection (not unknown argument/subcommand); stdout='{cli_stdout}' stderr='{cli_stderr}'"
    );

    // Raw RPC mail.send carrying a forged `_caller` from outside any tab PTY must also fail
    // with an identifiable Forbidden/caller rejection (not unknown method).
    let rpc_res = win.rpc(
        "mail.send",
        json!({
            "to": id_b,
            "body": "spoofed-rpc-body",
            "wants_answer": false,
            "_caller": {
                "tab_id": id_a,
                "session_id": sid_a,
            }
        }),
    );
    match rpc_res {
        Err(err) => assert!(
            is_caller_rejection_message(&err),
            "controller-forged RPC mail.send must fail with identifiable Forbidden/caller rejection (not unknown method), got '{err}'"
        ),
        Ok(val) => panic!("controller-forged RPC mail.send must be refused, got Ok({val})"),
    }

    // Seed one legitimate waiting letter from Tab A to Tab B so we can prove
    // unauthorized raw `mail.send` adds nothing and raw `mail.read` does not claim it.
    let legit_canary = "LEGIT_WAITING_CANARY_9911";
    let legit_send = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key legit-ctrl-1 --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let legit_res = ch_a.run_in_tab(&mut win, &legit_send, legit_canary.as_bytes());
    assert_eq!(legit_res.exit_code, 0, "stderr='{}'", legit_res.stderr);
    let legit_id = serde_json::from_str::<Value>(legit_res.stdout.trim()).expect("legit JSON")
        ["message_id"]
        .as_str()
        .expect("legit message_id")
        .to_owned();

    // Valid-params, no-identity raw RPC `mail.send` and `mail.read` must be refused.
    let unauth_send = win.rpc(
        "mail.send",
        json!({
            "to": id_b,
            "body": "unauth-valid-body",
            "wants_answer": false,
        }),
    );
    match unauth_send {
        Err(err) => assert!(
            is_caller_rejection_message(&err),
            "unauthenticated raw mail.send must fail with caller rejection, got '{err}'"
        ),
        Ok(val) => panic!("unauthenticated raw mail.send must be refused, got Ok({val})"),
    }
    let unauth_read = win.rpc("mail.read", json!({ "limit": 10 }));
    match unauth_read {
        Err(err) => assert!(
            is_caller_rejection_message(&err),
            "unauthenticated raw mail.read must fail with caller rejection, got '{err}'"
        ),
        Ok(val) => panic!("unauthenticated raw mail.read must be refused, got Ok({val})"),
    }

    // Real recipient Tab B must receive only the single legitimate letter.
    let b_read_cmd = format!(
        "RUSTERM_SOCKET={} {} mail read --limit 10 --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let b_read_res = ch_b.run_in_tab(&mut win, &b_read_cmd, b"");
    assert_eq!(b_read_res.exit_code, 0, "stderr='{}'", b_read_res.stderr);
    let b_read_json: Value = serde_json::from_str(b_read_res.stdout.trim()).expect("b read JSON");
    assert_eq!(
        b_read_json["letters"].as_array().map(Vec::len),
        Some(1),
        "only the legitimate letter should exist and remain unclaimed: {b_read_json}"
    );
    assert_eq!(
        b_read_json["letters"][0]["summary"]["message_id"].as_str(),
        Some(legit_id.as_str())
    );
    assert!(b_read_res.stdout.contains(legit_canary));

    ch_a.stop();
    ch_b.stop();
}

struct DaemonGuard {
    socket: PathBuf,
    server: Option<rusterm::daemon::DaemonServer>,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = rusterm::daemon_client::DaemonClient::connect(&self.socket).map(|c| c.shutdown());
        if let Some(server) = self.server.take() {
            server.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

impl ControlWindow {
    fn open_with_daemon(daemon_sock: PathBuf, store_file: Option<PathBuf>) -> Self {
        let socket_dir = SocketDir::new();
        let socket = socket_dir.socket_path();
        let sock_for_app = socket.clone();
        let mut harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    opts.alone();
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                store_file,
                std::sync::Arc::new(rusterm::notify::NoopNotifier),
                daemon_sock,
                Some(sock_for_app),
            )
        });
        harness.draw();
        let deadline = Instant::now() + PATIENCE;
        while !socket.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for daemon control socket {}",
                socket.display()
            );
            harness.take_wake(Duration::from_millis(10));
        }
        Self {
            harness,
            socket,
            _socket_dir: socket_dir,
        }
    }
}

#[test]
fn daemon_backed_tabs_roundtrip_cli_mcp_and_reattach_preserves_leader_identity() {
    let temp = TempDir::new("daemon-e2e");
    let daemon_dir = SocketDir::new();
    let daemon_sock = daemon_dir.daemon_socket_path();
    let server = rusterm::daemon::DaemonServer::start(&daemon_sock).expect("start DaemonServer");
    let _daemon_guard = DaemonGuard {
        socket: daemon_sock.clone(),
        server: Some(server),
    };
    let store_file = temp.0.join("workspaces.json");

    let mut win1 = ControlWindow::open_with_daemon(daemon_sock.clone(), Some(store_file.clone()));
    let ((_sid_a, _id_a, mut ch_a), (_sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win1, &temp);

    let canary = "DAEMON_WIRE_CANARY_8821";
    let send_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key daemon-send-1 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let send_res = ch_a.run_in_tab(&mut win1, &send_cmd, canary.as_bytes());
    assert_eq!(
        send_res.exit_code, 0,
        "daemon-backed Tab A CLI mail send must succeed; stdout='{}' stderr='{}'",
        send_res.stdout, send_res.stderr
    );
    assert!(!send_res.stdout.contains(canary), "send stdout leaked body");
    assert!(!send_res.stderr.contains(canary), "send stderr leaked body");
    let send_json: Value = serde_json::from_str(send_res.stdout.trim()).expect("send JSON");
    let message_id = send_json["message_id"]
        .as_str()
        .expect("send returned message_id")
        .to_owned();

    // Tab B reads via real MCP stdio inside its daemon-owned PTY.
    let mcp_cmd = format!(
        "RUSTERM_SOCKET={} {} mcp",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let mcp_input = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "rusterm_mail_read", "arguments": { "limit": 10, "key": "daemon-read-1" } }
        }),
    );
    let mcp_res = ch_b.run_in_tab(&mut win1, &mcp_cmd, mcp_input.as_bytes());
    assert_eq!(mcp_res.exit_code, 0, "stderr='{}'", mcp_res.stderr);
    let line: Value = serde_json::from_str(mcp_res.stdout.trim()).expect("MCP JSON line");
    assert_ne!(line["result"]["isError"], true, "read failed: {line}");
    let read_text = line["result"]["content"][0]["text"]
        .as_str()
        .expect("read text");
    assert!(read_text.contains(canary), "daemon MCP read missing body");

    // Reattach a second GUI window to the SAME running DaemonServer and store_file.
    drop(win1);
    let mut win2 = ControlWindow::open_with_daemon(daemon_sock, Some(store_file));
    let show_cmd = format!(
        "RUSTERM_SOCKET={} {} mail show {} --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&message_id),
    );
    let show_res = ch_b.run_in_tab(&mut win2, &show_cmd, b"");
    assert_eq!(
        show_res.exit_code, 0,
        "reattached daemon-backed Tab B mail show must still verify leader identity; stdout='{}' stderr='{}'",
        show_res.stdout, show_res.stderr
    );
    assert!(
        show_res.stdout.contains(canary),
        "reattached show missing letter body"
    );

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn two_windows_with_distinct_store_files_isolate_their_mailbox_stores() {
    let temp1 = TempDir::new("store-iso-1");
    let temp2 = TempDir::new("store-iso-2");
    let store1 = temp1.0.join("workspaces.json");
    let store2 = temp2.0.join("workspaces.json");

    let mut win1 = ControlWindow::open(&temp1, Some(store1.clone()));
    let mut win2 = ControlWindow::open(&temp2, Some(store2));

    let ((_sid_a1, _id_a1, mut ch_a1), (_sid_b1, id_b1, mut ch_b1)) =
        open_two_synthetic_tabs(&mut win1, &temp1);
    let ((_sid_a2, _id_a2, mut ch_a2), (_sid_b2, id_b2, mut ch_b2)) =
        open_two_synthetic_tabs(&mut win2, &temp2);

    let canary = "WIN1_ONLY_CANARY_5501";
    let send_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key iso-send-1 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b1),
    );
    let send_res = ch_a1.run_in_tab(&mut win1, &send_cmd, canary.as_bytes());
    assert_eq!(
        send_res.exit_code, 0,
        "win1 send must succeed; stdout='{}' stderr='{}'",
        send_res.stdout, send_res.stderr
    );
    let send_json: Value = serde_json::from_str(send_res.stdout.trim()).expect("send JSON");
    let msg_id = send_json["message_id"]
        .as_str()
        .expect("message_id")
        .to_owned();

    let canary2 = "WIN2_ONLY_CANARY_6602";
    let send2_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key iso-send-2 --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b2),
    );
    let send2_res = ch_a2.run_in_tab(&mut win2, &send2_cmd, canary2.as_bytes());
    assert_eq!(
        send2_res.exit_code, 0,
        "win2 send must succeed; stdout='{}' stderr='{}'",
        send2_res.stdout, send2_res.stderr
    );
    let send2_json: Value = serde_json::from_str(send2_res.stdout.trim()).expect("send2 JSON");
    let msg2_id = send2_json["message_id"]
        .as_str()
        .expect("win2 message_id")
        .to_owned();
    assert_ne!(msg_id, msg2_id, "each window must generate its own message");

    // Claim Window 2's letter in Window 2's own store.
    let read2_cmd = format!(
        "RUSTERM_SOCKET={} {} mail read --limit 10 --key iso-read-2 --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let read2_res = ch_b2.run_in_tab(&mut win2, &read2_cmd, b"");
    assert_eq!(read2_res.exit_code, 0, "stderr='{}'", read2_res.stderr);
    let read2_json: Value = serde_json::from_str(read2_res.stdout.trim()).expect("read2 JSON");
    assert_eq!(
        read2_json["letters"][0]["summary"]["message_id"].as_str(),
        Some(msg2_id.as_str())
    );
    assert!(read2_res.stdout.contains(canary2));

    // Both windows must have their own real initialized mailbox store under their
    // respective `store_file` parent directories, with distinct `db_id` markers.
    let marker1_path = temp1.0.join("mailbox").join("format");
    let marker2_path = temp2.0.join("mailbox").join("format");
    assert!(
        temp1.0.join("mailbox").is_dir() && marker1_path.is_file(),
        "expected initialized window 1 mailbox store under {}",
        temp1.0.display()
    );
    assert!(
        temp2.0.join("mailbox").is_dir() && marker2_path.is_file(),
        "expected initialized window 2 mailbox store under {}",
        temp2.0.display()
    );
    let marker1: Value = serde_json::from_slice(&fs::read(&marker1_path).expect("read marker1"))
        .expect("parse marker1");
    let marker2: Value = serde_json::from_slice(&fs::read(&marker2_path).expect("read marker2"))
        .expect("parse marker2");
    let db1 = marker1["db_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .expect("marker1 db_id must be a non-empty string");
    let db2 = marker2["db_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .expect("marker2 db_id must be a non-empty string");
    assert_ne!(
        db1, db2,
        "distinct windows must have distinct mailbox database identities"
    );

    // Cross-checks: neither window can see the other's message_id in status or sent list.
    let status2_cmd = format!(
        "RUSTERM_SOCKET={} {} mail status {} --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&msg_id),
    );
    let status2_res = ch_a2.run_in_tab(&mut win2, &status2_cmd, b"");
    assert_ne!(
        status2_res.exit_code, 0,
        "win2 must not see win1's message; stdout='{}' stderr='{}'",
        status2_res.stdout, status2_res.stderr
    );
    assert!(
        !status2_res.stdout.contains(canary) && !status2_res.stderr.contains(canary),
        "win2 status leaked win1 body"
    );

    let status1_of_2_cmd = format!(
        "RUSTERM_SOCKET={} {} mail status {} --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&msg2_id),
    );
    let status1_of_2_res = ch_a1.run_in_tab(&mut win1, &status1_of_2_cmd, b"");
    assert_ne!(
        status1_of_2_res.exit_code, 0,
        "win1 must not see win2's message; stdout='{}' stderr='{}'",
        status1_of_2_res.stdout, status1_of_2_res.stderr
    );
    assert!(
        !status1_of_2_res.stdout.contains(canary2) && !status1_of_2_res.stderr.contains(canary2),
        "win1 status leaked win2 body"
    );

    let list1_cmd = format!(
        "RUSTERM_SOCKET={} {} mail list --sent --limit 20 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let list1_res = ch_a1.run_in_tab(&mut win1, &list1_cmd, b"");
    assert_eq!(list1_res.exit_code, 0, "stderr='{}'", list1_res.stderr);
    assert!(list1_res.stdout.contains(&msg_id));
    assert!(!list1_res.stdout.contains(&msg2_id));

    let list2_cmd = format!(
        "RUSTERM_SOCKET={} {} mail list --sent --limit 20 --json",
        sh_quote(&win2.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let list2_res = ch_a2.run_in_tab(&mut win2, &list2_cmd, b"");
    assert_eq!(list2_res.exit_code, 0, "stderr='{}'", list2_res.stderr);
    assert!(list2_res.stdout.contains(&msg2_id));
    assert!(!list2_res.stdout.contains(&msg_id));

    // Recipient cannot `show` an unread letter before claiming it with `read`.
    let show_unread_cmd = format!(
        "RUSTERM_SOCKET={} {} mail show {} --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&msg_id),
    );
    let show_unread_res = ch_b1.run_in_tab(&mut win1, &show_unread_cmd, b"");
    assert_ne!(
        show_unread_res.exit_code, 0,
        "win1 recipient must not show unread letter before read; stdout='{}' stderr='{}'",
        show_unread_res.stdout, show_unread_res.stderr
    );
    assert!(
        !show_unread_res.stdout.contains(canary) && !show_unread_res.stderr.contains(canary),
        "unread show leaked win1 body"
    );

    // Claim the letter via real CLI `mail read --json --key` before closing win1.
    let read_cmd = format!(
        "RUSTERM_SOCKET={} {} mail read --limit 10 --key iso-read-1 --json",
        sh_quote(&win1.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
    );
    let read_res = ch_b1.run_in_tab(&mut win1, &read_cmd, b"");
    assert_eq!(
        read_res.exit_code, 0,
        "win1 recipient mail read must succeed; stdout='{}' stderr='{}'",
        read_res.stdout, read_res.stderr
    );
    let read_json: Value = serde_json::from_str(read_res.stdout.trim()).expect("read JSON");
    assert_eq!(read_json["letters"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        read_json["letters"][0]["summary"]["message_id"].as_str(),
        Some(msg_id.as_str())
    );
    assert!(
        read_res.stdout.contains(canary),
        "win1 mail read missing letter body"
    );

    // Wait for Window 1 to persist `id_b1` into its own `workspaces.json` before reopening.
    let deadline = Instant::now() + PATIENCE;
    while !fs::read_to_string(&store1).is_ok_and(|text| text.contains(&id_b1)) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for win1 to persist tab_id {id_b1} in {}",
            store1.display()
        );
        win1.harness.take_wake(Duration::from_millis(20));
    }
    ch_a1.stop();
    ch_b1.stop();
    drop(win1);

    // Reopen Window 1 with its original `store1` and attach a fresh side-channel loop
    // inside the restored tab matching original stable `id_b1`.
    let mut win1_reopen = ControlWindow::open(&temp1, Some(store1));
    let list_reopen = win1_reopen.rpc_ok("tab.list", json!({}));
    let sid_b1_reopen = list_reopen["tabs"]
        .as_array()
        .expect("reopened tabs")
        .iter()
        .find(|t| t["tab_id"].as_str() == Some(id_b1.as_str()))
        .and_then(|t| t["session_id"].as_u64())
        .unwrap_or_else(|| panic!("restored tab_id {id_b1} not live after reopen: {list_reopen}"));
    let mut ch_b1_reopen = TabSideChannel::new(&temp1, "tab-b-reopen");
    win1_reopen.rpc_ok(
        "tab.send",
        json!({ "session_id": sid_b1_reopen, "text": format!("{}\n", ch_b1_reopen.script()) }),
    );
    win1_reopen.wait_file(&ch_b1_reopen.dir.join("ready"));

    let show1_cmd = format!(
        "RUSTERM_SOCKET={} {} mail show {} --json",
        sh_quote(&win1_reopen.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&msg_id),
    );
    let show1_res = ch_b1_reopen.run_in_tab(&mut win1_reopen, &show1_cmd, b"");
    assert_eq!(
        show1_res.exit_code, 0,
        "reopened win1 must still access its persisted mailbox; stdout='{}' stderr='{}'",
        show1_res.stdout, show1_res.stderr
    );
    assert!(
        show1_res.stdout.contains(canary),
        "reopened win1 show missing body"
    );

    ch_b1_reopen.stop();
    ch_a2.stop();
    ch_b2.stop();
}

#[test]
fn window_without_store_file_and_self_claimed_store_path_are_refused() {
    let temp = TempDir::new("no-root-refuse");
    let mut win = ControlWindow::open(&temp, None);
    let ((_sid_a, _id_a, mut ch_a), (_sid_b, id_b, ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);

    // Without a trusted `workspaces.json` store_file, mail must refuse conservatively.
    let send_cmd = format!(
        "RUSTERM_SOCKET={} {} mail send {} --key no-root-1 --json",
        sh_quote(&win.socket.to_string_lossy()),
        sh_quote(RUST_BIN),
        sh_quote(&id_b),
    );
    let send_res = ch_a.run_in_tab(&mut win, &send_cmd, b"must-not-write-home");
    assert_ne!(
        send_res.exit_code, 0,
        "window without trusted store_file must refuse mail; stdout='{}' stderr='{}'",
        send_res.stdout, send_res.stderr
    );
    let combined = format!("{}\n{}", send_res.stdout, send_res.stderr).to_ascii_lowercase();
    assert!(
        combined.contains("forbidden")
            || combined.contains("store root")
            || combined.contains("unavailable"),
        "expected explicit missing-store-root refusal, got: {combined}"
    );
    assert!(
        !temp.0.join("mailbox").exists(),
        "no mailbox directory may be created when store_file is None"
    );

    // Raw RPC attempting to pass a self-claimed store path / profile field must be refused.
    let rpc_err = win.rpc(
        "mail.send",
        json!({
            "to": id_b,
            "body": "should-fail",
            "store_path": temp.0.join("evil-mailbox").to_string_lossy(),
            "profile_id": "default",
        }),
    );
    assert!(
        rpc_err.is_err(),
        "raw RPC carrying self-claimed store_path/profile_id must be refused, got {rpc_err:?}"
    );
    assert!(
        !temp.0.join("evil-mailbox").exists(),
        "self-claimed store_path must never be created"
    );

    ch_a.stop();
    ch_b.stop();
}
