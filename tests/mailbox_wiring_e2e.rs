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
use surface_app::Event;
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

    fn start_in_tab(&mut self, shell_cmd: &str, stdin_bytes: &[u8]) -> u64 {
        self.seq += 1;
        let seq = self.seq;
        let cmd_path = self.dir.join(format!("cmd.{seq}"));
        let stdin_path = self.dir.join(format!("stdin.{seq}"));
        let next_tmp = self.dir.join("next.tmp");
        let next_path = self.dir.join("next");

        fs::write(&cmd_path, shell_cmd).expect("write tab cmd");
        fs::write(&stdin_path, stdin_bytes).expect("write tab stdin");
        fs::write(&next_tmp, seq.to_string()).expect("write next.tmp");
        fs::rename(&next_tmp, &next_path).expect("publish next");
        seq
    }

    fn finish_in_tab(&self, win: &mut ControlWindow, seq: u64) -> CmdResult {
        let stdout_path = self.dir.join(format!("stdout.{seq}"));
        let stderr_path = self.dir.join(format!("stderr.{seq}"));
        let status_path = self.dir.join(format!("status.{seq}"));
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

    fn run_in_tab(
        &mut self,
        win: &mut ControlWindow,
        shell_cmd: &str,
        stdin_bytes: &[u8],
    ) -> CmdResult {
        let seq = self.start_in_tab(shell_cmd, stdin_bytes);
        self.finish_in_tab(win, seq)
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

fn parse_mcp_json_text(line: &Value) -> Value {
    let text = line["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("expected MCP text payload in {line}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("invalid MCP inner JSON ({e}): {text}"))
}

#[test]
fn all_seven_mail_ops_roundtrip_cli_and_mcp_with_idempotency_and_states() {
    let temp = TempDir::new("seven-ops-e2e");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((_sid_a, id_a, mut ch_a), (_sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);

    // Register a known tab C that is NEVER started (no PTY launched).
    let work_c = temp.sub_private("work-c-unstarted");
    let tab_c = win.rpc_ok(
        "tab.open",
        json!({ "cwd": work_c.to_string_lossy(), "name": "tab-c-idle", "focus": false }),
    );
    let sid_c = tab_c["session_id"].as_u64().expect("tab_c session_id");
    let id_c = lookup_tab_id(&mut win, sid_c);
    win.rpc_ok("tab.close", json!({ "session_id": sid_c, "force": false }));
    let tabs_before = win.rpc_ok("tab.list", json!({}));

    let canary_send = "SEVEN_CANARY_SEND_9001";
    let canary_withdraw = "SEVEN_CANARY_WITHDRAW_9002";
    let canary_reply = "SEVEN_CANARY_REPLY_9003";
    let canary_mcp_withdraw = "SEVEN_CANARY_MCP_WD_9004";
    let canary_unstarted = "SEVEN_CANARY_IDLE_C_9005";
    let all_canaries = [
        canary_send,
        canary_withdraw,
        canary_reply,
        canary_mcp_withdraw,
        canary_unstarted,
    ];
    let sock = sh_quote(&win.socket.to_string_lossy());
    let bin = sh_quote(RUST_BIN);

    // --- Phase 1: CLI A send/retry/withdraw/status ---
    let send1 = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key s7-1 --json",
            sh_quote(&id_b)
        ),
        canary_send.as_bytes(),
    );
    assert_eq!(send1.exit_code, 0, "stderr='{}'", send1.stderr);
    for c in all_canaries {
        assert!(!send1.stdout.contains(c) && !send1.stderr.contains(c));
    }
    let send1_json: Value = serde_json::from_str(send1.stdout.trim()).expect("send1 json");
    assert_eq!(send1_json["deduplicated"], json!(false));
    let msg_1 = send1_json["message_id"]
        .as_str()
        .expect("msg_1 id")
        .to_owned();

    // Same-key send retry must deduplicate without creating a second letter.
    let send1_retry = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key s7-1 --json",
            sh_quote(&id_b)
        ),
        canary_send.as_bytes(),
    );
    assert_eq!(send1_retry.exit_code, 0, "stderr='{}'", send1_retry.stderr);
    let send1_retry_json: Value =
        serde_json::from_str(send1_retry.stdout.trim()).expect("send1 retry json");
    assert_eq!(send1_retry_json["deduplicated"], json!(true));
    assert_eq!(send1_retry_json["message_id"], json!(msg_1));

    // Send an unread letter and withdraw it via CLI A.
    let send_wd = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key s7-w1 --json",
            sh_quote(&id_b)
        ),
        canary_withdraw.as_bytes(),
    );
    assert_eq!(send_wd.exit_code, 0, "stderr='{}'", send_wd.stderr);
    let send_wd_json: Value = serde_json::from_str(send_wd.stdout.trim()).expect("send_wd json");
    let msg_wd = send_wd_json["message_id"]
        .as_str()
        .expect("msg_wd id")
        .to_owned();

    let wd1 = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail withdraw {} --json",
            sh_quote(&msg_wd)
        ),
        b"",
    );
    assert_eq!(wd1.exit_code, 0, "stderr='{}'", wd1.stderr);
    assert!(!wd1.stdout.contains(canary_withdraw) && !wd1.stderr.contains(canary_withdraw));
    let wd1_json: Value = serde_json::from_str(wd1.stdout.trim()).expect("wd1 json");
    assert_eq!(wd1_json["state"], json!("withdrawn"));
    assert_eq!(wd1_json["already_withdrawn"], json!(false));

    let wd2 = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail withdraw {} --json",
            sh_quote(&msg_wd)
        ),
        b"",
    );
    assert_eq!(wd2.exit_code, 0, "stderr='{}'", wd2.stderr);
    let wd2_json: Value = serde_json::from_str(wd2.stdout.trim()).expect("wd2 json");
    assert_eq!(wd2_json["already_withdrawn"], json!(true));

    // Confirm status distinguishes waiting vs withdrawn.
    let st_waiting = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail status {} --json",
            sh_quote(&msg_1)
        ),
        b"",
    );
    assert_eq!(st_waiting.exit_code, 0, "stderr='{}'", st_waiting.stderr);
    assert!(!st_waiting.stdout.contains(canary_send) && !st_waiting.stderr.contains(canary_send));
    let st_waiting_json: Value =
        serde_json::from_str(st_waiting.stdout.trim()).expect("st_waiting json");
    assert_eq!(st_waiting_json["summary"]["state"], json!("waiting"));
    assert_eq!(st_waiting_json["summary"]["answered"], json!(false));
    assert_eq!(st_waiting_json["summary"]["reply_count"], json!(0));

    // Send to closed/unstarted tab C must be refused cleanly (never auto-start).
    let send_c = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key s7-c1 --json",
            sh_quote(&id_c)
        ),
        canary_unstarted.as_bytes(),
    );
    assert_ne!(send_c.exit_code, 0, "closed tab C must not accept new mail");
    assert!(!send_c.stdout.contains(canary_unstarted) && !send_c.stderr.contains(canary_unstarted));

    // --- Phase 2A: MCP B covers list, read, read replay, show, status (5 calls <= MAX_MAIL_WORKERS=8) ---
    let mcp_input_a = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"rusterm_mail_list","arguments":{"limit":10}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rusterm_mail_read","arguments":{"limit":10,"key":"r7-1"}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rusterm_mail_read","arguments":{"limit":10,"key":"r7-1"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rusterm_mail_show","arguments":{"message_id":msg_1}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"rusterm_mail_status","arguments":{"message_id":msg_1}}}),
    );
    let mcp_res_a = ch_b.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mcp"),
        mcp_input_a.as_bytes(),
    );
    assert_eq!(mcp_res_a.exit_code, 0, "stderr='{}'", mcp_res_a.stderr);
    for c in all_canaries {
        assert!(!mcp_res_a.stderr.contains(c), "MCP stderr leaked canary");
    }

    // --- Phase 2B: MCP B covers reply, reply replay, status, send (4 calls <= MAX_MAIL_WORKERS=8) ---
    let mcp_input_b = format!(
        "{}\n{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"rusterm_mail_reply","arguments":{"reply_to_id":msg_1,"body":canary_reply,"key":"rep7-1"}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"rusterm_mail_reply","arguments":{"reply_to_id":msg_1,"body":canary_reply,"key":"rep7-1"}}}),
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"rusterm_mail_status","arguments":{"message_id":msg_1}}}),
        json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"rusterm_mail_send","arguments":{"to":id_a,"body":canary_mcp_withdraw,"key":"s7-b-wd"}}}),
    );
    let mcp_res_b = ch_b.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mcp"),
        mcp_input_b.as_bytes(),
    );
    assert_eq!(mcp_res_b.exit_code, 0, "stderr='{}'", mcp_res_b.stderr);
    for c in all_canaries {
        assert!(!mcp_res_b.stderr.contains(c), "MCP stderr leaked canary");
    }

    let mut by_id: std::collections::BTreeMap<u64, Value> = std::collections::BTreeMap::new();
    for line in mcp_res_a
        .stdout
        .lines()
        .chain(mcp_res_b.stdout.lines())
        .filter(|l| !l.trim().is_empty())
    {
        let val: Value = serde_json::from_str(line).expect("valid MCP JSON-RPC line");
        let id = val["id"]
            .as_u64()
            .unwrap_or_else(|| panic!("MCP response missing numeric id: {val}"));
        assert!(
            by_id.insert(id, val).is_none(),
            "duplicate MCP response for id {id}"
        );
    }
    assert_eq!(
        by_id.len(),
        9,
        "expected 9 unique MCP responses keyed by id 1..=9, got ids={:?}",
        by_id.keys().collect::<Vec<_>>()
    );
    let take_ok = |id: u64| -> &Value {
        let resp = by_id
            .get(&id)
            .unwrap_or_else(|| panic!("missing MCP response for id {id}"));
        let safe_err_text = resp["result"]["content"][0]["text"]
            .as_str()
            .filter(|t| all_canaries.iter().all(|c| !t.contains(c)))
            .unwrap_or("<redacted>");
        let safe_diag = format!(
            "id={id} has_error={} error_code={:?} is_error={:?} sc_outcome={:?} sc_code={:?} err_text={safe_err_text:?}",
            resp.get("error").is_some(),
            resp["error"].get("code"),
            resp["result"].get("isError"),
            resp["result"]["structuredContent"].get("outcome"),
            resp["result"]["structuredContent"].get("code"),
        );
        assert!(
            resp.get("error").is_none() && resp["result"]["isError"] == json!(false),
            "MCP call id={id} must succeed with isError=false ({safe_diag})"
        );
        resp
    };

    // 1: list must not leak body canary.
    let resp_1 = take_ok(1);
    assert!(!resp_1.to_string().contains(canary_send));
    // 2: read returns msg_1 with canary.
    let resp_2 = take_ok(2);
    let read_val = parse_mcp_json_text(resp_2);
    assert_eq!(
        read_val["replayed"],
        json!(false),
        "MCP read id=2 must return replayed=false; keys={:?}",
        read_val.as_object().map(|m| m.keys().collect::<Vec<_>>())
    );
    assert!(resp_2.to_string().contains(canary_send));
    // 3: read replay with same key recovers exact same batch.
    let resp_3 = take_ok(3);
    let read_replay = parse_mcp_json_text(resp_3);
    assert_eq!(read_replay["replayed"], json!(true));
    assert_eq!(
        read_replay["letters"][0]["summary"]["message_id"],
        json!(msg_1)
    );
    assert!(resp_3.to_string().contains(canary_send));
    // 4: show returns body.
    let resp_4 = take_ok(4);
    assert!(resp_4.to_string().contains(canary_send));
    // 5: status before reply is read & unanswered (no body).
    let resp_5 = take_ok(5);
    let st_read = parse_mcp_json_text(resp_5);
    assert_eq!(st_read["summary"]["state"], json!("read"));
    assert_eq!(st_read["summary"]["answered"], json!(false));
    assert!(!resp_5.to_string().contains(canary_send));
    // 6 & 7: reply and same-key reply replay deduplicate without leaking body.
    let resp_6 = take_ok(6);
    let rep1 = parse_mcp_json_text(resp_6);
    assert_eq!(rep1["deduplicated"], json!(false));
    assert!(!resp_6.to_string().contains(canary_reply));
    let reply_id = rep1["message_id"].as_str().expect("reply_id").to_owned();
    let resp_7 = take_ok(7);
    let rep2 = parse_mcp_json_text(resp_7);
    assert_eq!(rep2["deduplicated"], json!(true));
    assert_eq!(rep2["message_id"], json!(reply_id));
    assert!(!resp_7.to_string().contains(canary_reply));
    // 8: status after reply is read & answered with reply_count=1.
    let resp_8 = take_ok(8);
    let st_ans = parse_mcp_json_text(resp_8);
    assert_eq!(st_ans["summary"]["state"], json!("read"));
    assert_eq!(st_ans["summary"]["answered"], json!(true));
    assert_eq!(st_ans["summary"]["reply_count"], json!(1));
    assert!(!resp_8.to_string().contains(canary_send));
    // 9: MCP B sends unread letter to withdraw in Phase 3.
    let resp_9 = take_ok(9);
    let b_wd = parse_mcp_json_text(resp_9);
    assert!(!resp_9.to_string().contains(canary_mcp_withdraw));
    let msg_b_wd = b_wd["message_id"].as_str().expect("msg_b_wd").to_owned();

    // --- Phase 3: MCP B withdraw + CLI A human-readable list/read/status + show ---
    let wd_mcp_input = format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"rusterm_mail_withdraw","arguments":{"message_id":msg_b_wd}}}),
    );
    let wd_mcp = ch_b.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mcp"),
        wd_mcp_input.as_bytes(),
    );
    assert_eq!(wd_mcp.exit_code, 0, "stderr='{}'", wd_mcp.stderr);
    let wd_mcp_line: Value = serde_json::from_str(wd_mcp.stdout.trim()).expect("wd mcp line");
    let wd_mcp_val = parse_mcp_json_text(&wd_mcp_line);
    assert_eq!(wd_mcp_val["state"], json!("withdrawn"));
    assert!(!wd_mcp.stdout.contains(canary_mcp_withdraw));

    // Withdrawing an already-read letter must fail cleanly.
    let wd_read_err = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail withdraw {} --json",
            sh_quote(&msg_1)
        ),
        b"",
    );
    assert_ne!(wd_read_err.exit_code, 0);
    assert!(!wd_read_err.stdout.contains(canary_send) && !wd_read_err.stderr.contains(canary_send));

    // Human-readable CLI outputs on Tab A: list/status hide body, read shows reply canary.
    let list_human = ch_a.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mail list"),
        b"",
    );
    assert_eq!(list_human.exit_code, 0, "stderr='{}'", list_human.stderr);
    for c in all_canaries {
        assert!(!list_human.stdout.contains(c) && !list_human.stderr.contains(c));
    }

    let read_human = ch_a.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mail read --key r7-a1"),
        b"",
    );
    assert_eq!(read_human.exit_code, 0, "stderr='{}'", read_human.stderr);
    assert!(
        read_human.stdout.contains(canary_reply),
        "explicit CLI read must show reply body; got='{}'",
        read_human.stdout
    );
    assert!(!read_human.stderr.contains(canary_reply));

    let st_human = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail status {}",
            sh_quote(&msg_1)
        ),
        b"",
    );
    assert_eq!(st_human.exit_code, 0, "stderr='{}'", st_human.stderr);
    assert!(st_human.stdout.contains("answered=true"));
    assert!(st_human.stdout.contains("replies=1"));
    assert!(!st_human.stdout.contains(canary_send));

    let show_reply = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail show {} --json",
            sh_quote(&reply_id)
        ),
        b"",
    );
    assert_eq!(show_reply.exit_code, 0, "stderr='{}'", show_reply.stderr);
    assert!(show_reply.stdout.contains(canary_reply));

    // --- Phase 4: tab list, active focus, and tab C unchanged ---
    let tabs_after = win.rpc_ok("tab.list", json!({}));
    assert_eq!(
        tabs_after["tabs"].as_array().map(Vec::len),
        tabs_before["tabs"].as_array().map(Vec::len)
    );
    assert_eq!(
        tabs_after["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .position(|t| t["active"] == json!(true)),
        tabs_before["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .position(|t| t["active"] == json!(true)),
        "mail operations must not change focused tab"
    );

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn cli_reply_retry_and_mcp_send_retry_deduplicate_without_leaking_body() {
    let temp = TempDir::new("cli-reply-mcp-send");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((_sid_a, _id_a, mut ch_a), (_sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);
    let sock = sh_quote(&win.socket.to_string_lossy());
    let bin = sh_quote(RUST_BIN);

    let canary_init = "CR_CANARY_INIT_701";
    let canary_cli_reply = "CR_CANARY_REPLY_702";
    let canary_mcp_send = "CR_CANARY_MCP_SEND_703";

    // Seed an initial letter from A to B via CLI, read it on B via CLI.
    let init = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key cr-init-1 --json",
            sh_quote(&id_b)
        ),
        canary_init.as_bytes(),
    );
    assert_eq!(init.exit_code, 0, "stderr='{}'", init.stderr);
    let init_json: Value = serde_json::from_str(init.stdout.trim()).expect("init json");
    let msg_id = init_json["message_id"]
        .as_str()
        .expect("init msg_id")
        .to_owned();

    let read_b = ch_b.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mail read --key cr-read-1 --json"),
        b"",
    );
    assert_eq!(read_b.exit_code, 0, "stderr='{}'", read_b.stderr);
    assert!(read_b.stdout.contains(canary_init));

    // CLI reply + same-key CLI reply retry on Tab B.
    let rep1 = ch_b.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail reply {} --key cr-rep-1 --json",
            sh_quote(&msg_id)
        ),
        canary_cli_reply.as_bytes(),
    );
    assert_eq!(rep1.exit_code, 0, "stderr='{}'", rep1.stderr);
    assert!(!rep1.stdout.contains(canary_cli_reply) && !rep1.stderr.contains(canary_cli_reply));
    let rep1_json: Value = serde_json::from_str(rep1.stdout.trim()).expect("rep1 json");
    assert_eq!(rep1_json["deduplicated"], json!(false));
    let reply_id = rep1_json["message_id"]
        .as_str()
        .expect("reply_id")
        .to_owned();

    let rep2 = ch_b.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail reply {} --key cr-rep-1 --json",
            sh_quote(&msg_id)
        ),
        canary_cli_reply.as_bytes(),
    );
    assert_eq!(rep2.exit_code, 0, "stderr='{}'", rep2.stderr);
    assert!(!rep2.stdout.contains(canary_cli_reply) && !rep2.stderr.contains(canary_cli_reply));
    let rep2_json: Value = serde_json::from_str(rep2.stdout.trim()).expect("rep2 json");
    assert_eq!(rep2_json["deduplicated"], json!(true));
    assert_eq!(rep2_json["message_id"], json!(reply_id));

    // Status reflects single reply.
    let st = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail status {} --json",
            sh_quote(&msg_id)
        ),
        b"",
    );
    assert_eq!(st.exit_code, 0, "stderr='{}'", st.stderr);
    let st_json: Value = serde_json::from_str(st.stdout.trim()).expect("st json");
    assert_eq!(st_json["summary"]["answered"], json!(true));
    assert_eq!(st_json["summary"]["reply_count"], json!(1));
    assert!(!st.stdout.contains(canary_init) && !st.stdout.contains(canary_cli_reply));

    // MCP send + same-key MCP send retry on Tab A.
    let mcp_input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"rusterm_mail_send","arguments":{"to":id_b,"body":canary_mcp_send,"key":"ms-dup-1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rusterm_mail_send","arguments":{"to":id_b,"body":canary_mcp_send,"key":"ms-dup-1"}}}),
    );
    let mcp_res = ch_a.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mcp"),
        mcp_input.as_bytes(),
    );
    assert_eq!(mcp_res.exit_code, 0, "stderr='{}'", mcp_res.stderr);
    assert!(!mcp_res.stderr.contains(canary_mcp_send));
    let lines: Vec<Value> = mcp_res
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid MCP JSON-RPC line"))
        .collect();
    assert_eq!(lines.len(), 2, "expected 2 MCP send responses: {lines:?}");
    let s1 = parse_mcp_json_text(&lines[0]);
    let s2 = parse_mcp_json_text(&lines[1]);
    assert_eq!(s1["deduplicated"], json!(false));
    assert_eq!(s2["deduplicated"], json!(true));
    assert_eq!(s1["message_id"], s2["message_id"]);
    assert!(!lines[0].to_string().contains(canary_mcp_send));
    assert!(!lines[1].to_string().contains(canary_mcp_send));

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn cli_human_read_and_show_preserve_newline_and_tab_and_escape_controls() {
    let temp = TempDir::new("cli-human-fmt");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((_sid_a, _id_a, mut ch_a), (_sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);
    let sock = sh_quote(&win.socket.to_string_lossy());
    let bin = sh_quote(RUST_BIN);

    let body = "alpha\tbeta\ngamma";
    let send_res = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key fmt-s1 --json",
            sh_quote(&id_b)
        ),
        body.as_bytes(),
    );
    assert_eq!(send_res.exit_code, 0, "stderr='{}'", send_res.stderr);
    let send_json: Value = serde_json::from_str(send_res.stdout.trim()).expect("send json");
    let msg_id = send_json["message_id"].as_str().expect("msg_id").to_owned();

    // Human-readable `mail read` (no --json) must NOT dump raw JSON and must preserve TAB/LF.
    let read_human = ch_b.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mail read --key fmt-r1"),
        b"",
    );
    assert_eq!(read_human.exit_code, 0, "stderr='{}'", read_human.stderr);
    assert!(!read_human.stderr.contains("alpha"));
    assert!(
        !read_human.stdout.trim_start().starts_with('{') && read_human.stdout.contains(body),
        "human CLI mail read must format text preserving literal TAB/LF (not raw JSON); got={:?}",
        read_human.stdout
    );

    // Human-readable `mail show` (no --json) must also preserve TAB/LF and not dump raw JSON.
    let show_human = ch_b.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail show {}",
            sh_quote(&msg_id)
        ),
        b"",
    );
    assert_eq!(show_human.exit_code, 0, "stderr='{}'", show_human.stderr);
    assert!(!show_human.stderr.contains("alpha"));
    assert!(
        !show_human.stdout.trim_start().starts_with('{') && show_human.stdout.contains(body),
        "human CLI mail show must format text preserving literal TAB/LF (not raw JSON); got={:?}",
        show_human.stdout
    );

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn cli_stdout_write_failure_after_commit_preserves_idempotency_for_send_and_read() {
    let temp = TempDir::new("cli-stdout-fail");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((_sid_a, _id_a, mut ch_a), (_sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);
    let sock = sh_quote(&win.socket.to_string_lossy());
    let bin = sh_quote(RUST_BIN);

    let canary = "PIPE_FAIL_CANARY_8801";
    // Real kernel pipe whose read end is closed BEFORE exec'ing the test binary
    // with the write end dup2'd to fd 1 (stdout). Guarantees deterministic EPIPE
    // on the first write without races, >&-, or read-only file tricks.
    let pipe_exec = "import os,sys; r,w=os.pipe(); os.close(r); os.dup2(w,1); os.close(w); os.execv(sys.argv[1], sys.argv[1:])";
    let pipe_py = sh_quote(pipe_exec);

    // Broken stdout pipe forces write/flush failure AFTER server committed mail.send.
    let send_closed = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} /usr/bin/python3 -c {pipe_py} {bin} mail send {} --key pipe-s1 --json",
            sh_quote(&id_b)
        ),
        canary.as_bytes(),
    );
    assert_eq!(
        send_closed.exit_code, 1,
        "broken stdout pipe after commit must exit 1; stderr='{}'",
        send_closed.stderr
    );
    assert!(
        send_closed
            .stderr
            .to_ascii_lowercase()
            .contains("committed"),
        "stderr must report committed outcome on output error; got='{}'",
        send_closed.stderr
    );
    assert!(!send_closed.stderr.contains(canary), "stderr leaked body");

    // Retrying with the same key must confirm the single committed message.
    let send_retry = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key pipe-s1 --json",
            sh_quote(&id_b)
        ),
        canary.as_bytes(),
    );
    assert_eq!(send_retry.exit_code, 0, "stderr='{}'", send_retry.stderr);
    let send_retry_json: Value = serde_json::from_str(send_retry.stdout.trim()).expect("retry");
    assert_eq!(send_retry_json["deduplicated"], json!(true));
    let msg_id = send_retry_json["message_id"]
        .as_str()
        .expect("msg_id")
        .to_owned();

    // Broken stdout pipe during `mail read --key` must exit 1 without leaking body,
    // and replaying with the same read key must recover the exact same letter.
    let read_closed = ch_b.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} /usr/bin/python3 -c {pipe_py} {bin} mail read --key pipe-r1 --json"
        ),
        b"",
    );
    assert_eq!(
        read_closed.exit_code, 1,
        "broken stdout pipe after read commit must exit 1; stderr='{}'",
        read_closed.stderr
    );
    assert!(
        read_closed
            .stderr
            .to_ascii_lowercase()
            .contains("committed"),
        "stderr must report committed outcome on read output error; got='{}'",
        read_closed.stderr
    );
    assert!(!read_closed.stderr.contains(canary), "stderr leaked body");

    let read_replay = ch_b.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mail read --key pipe-r1 --json"),
        b"",
    );
    assert_eq!(read_replay.exit_code, 0, "stderr='{}'", read_replay.stderr);
    let read_replay_json: Value = serde_json::from_str(read_replay.stdout.trim()).expect("replay");
    assert_eq!(read_replay_json["replayed"], json!(true));
    assert_eq!(
        read_replay_json["letters"][0]["summary"]["message_id"],
        json!(msg_id)
    );
    assert!(read_replay.stdout.contains(canary));

    ch_a.stop();
    ch_b.stop();
}

#[test]
fn busy_draft_recipient_receives_mail_without_pty_input_focus_or_process_change() {
    struct ReleaseGuard(PathBuf);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, b"release");
        }
    }

    let temp = TempDir::new("pty-quiet-busy-draft");
    let store_file = temp.0.join("workspaces.json");
    let mut win = ControlWindow::open(&temp, Some(store_file));
    let ((_sid_a, _id_a, mut ch_a), (sid_b, id_b, mut ch_b)) =
        open_two_synthetic_tabs(&mut win, &temp);

    let sock = sh_quote(&win.socket.to_string_lossy());
    let bin = sh_quote(RUST_BIN);

    let fg_dir = temp.sub_private("fg-b");
    let ready_file = fg_dir.join("ready");
    let release_file = fg_dir.join("release");
    let done_file = fg_dir.join("done");
    let draft_text = "my-live-draft";
    let _release_guard = ReleaseGuard(release_file.clone());

    // Foreground Python stand-in (NO `&`): owns `/dev/tty` in raw mode, asserts
    // `tcgetpgrp == getpgrp`, reports OSC 7501 `app=claude:state=working`, maintains its live draft
    // buffer purely from bytes actually received on `/dev/tty`, enforces a bounded internal
    // deadline, and answers unique nonce probes with its live PID/PGID/tcgetpgrp/byte log/draft.
    let fg_py = fg_dir.join("fg_busy.py");
    fs::write(
        &fg_py,
        r#"import json, os, select, sys, termios, time, tty
coord, ready_path, release_path, done_path = sys.argv[1:5]
fd = os.open("/dev/tty", os.O_RDWR | os.O_NONBLOCK)
saved = termios.tcgetattr(fd)
raw_buf = bytearray()
draft = bytearray()
deadline = time.monotonic() + 30.0
done_snap = None

def write_atomic(path, payload):
    tmp = f"{path}.tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(payload, f)
        f.flush()
    os.replace(tmp, path)

def snapshot(nonce):
    return {
        "nonce": nonce,
        "pid": os.getpid(),
        "pgid": os.getpgrp(),
        "tcgetpgrp": os.tcgetpgrp(fd),
        "total_bytes": len(raw_buf),
        "raw_bytes_hex": raw_buf.hex(),
        "draft": draft.decode("utf-8", errors="replace"),
    }

def handle_probes():
    for name in os.listdir(coord):
        if name.startswith("probe."):
            nonce = name[len("probe."):]
            os.remove(os.path.join(coord, name))
            write_atomic(os.path.join(coord, f"ack.{nonce}"), snapshot(nonce))

try:
    tty.setraw(fd)
    # Report genuine busy/working status via supported OSC 7501 format and draw empty prompt.
    os.write(fd, b"\x1b]7501;app=claude:state=working\x07\r\n> ")
    write_atomic(ready_path, snapshot("ready"))
    while not os.path.exists(release_path) and time.monotonic() < deadline:
        handle_probes()
        r, _, _ = select.select([fd], [], [], 0.02)
        if r:
            chunk = os.read(fd, 4096)
            if chunk:
                raw_buf.extend(chunk)
                draft.extend(chunk)
                os.write(fd, b"\r\x1b[2K> " + draft)
    handle_probes()
    done_snap = snapshot("done")
finally:
    if done_snap is None:
        try:
            done_snap = snapshot("done")
        except OSError:
            done_snap = {"nonce": "done", "error": "snapshot failed before close"}
    try:
        termios.tcsetattr(fd, termios.TCSANOW, saved)
    finally:
        os.close(fd)
    write_atomic(done_path, done_snap)
"#,
    )
    .expect("write fg_busy.py");

    // Two-phase foreground launch inside Tab B's PTY session (NO `&`).
    let fg_seq = ch_b.start_in_tab(
        &format!(
            "exec /usr/bin/python3 {} {} {} {} {}",
            sh_quote(&fg_py.to_string_lossy()),
            sh_quote(&fg_dir.to_string_lossy()),
            sh_quote(&ready_file.to_string_lossy()),
            sh_quote(&release_file.to_string_lossy()),
            sh_quote(&done_file.to_string_lossy()),
        ),
        b"",
    );
    let fg_status_path = ch_b.dir.join(format!("status.{fg_seq}"));
    let fg_stderr_path = ch_b.dir.join(format!("stderr.{fg_seq}"));
    let bounded_stderr = || {
        let raw = fs::read_to_string(&fg_stderr_path).unwrap_or_default();
        let trimmed: String = raw.chars().take(512).collect();
        trimmed
    };
    let ready_deadline = Instant::now() + PATIENCE;
    while !ready_file.exists() {
        if fg_status_path.exists() {
            let status = fs::read_to_string(&fg_status_path).unwrap_or_default();
            panic!(
                "Tab B foreground logger exited before ready (status={}): stderr='{}'",
                status.trim(),
                bounded_stderr()
            );
        }
        assert!(
            Instant::now() < ready_deadline,
            "timed out waiting for Tab B ready: next_exists={} cmd_exists={} status_exists={} stderr='{}'",
            ch_b.dir.join("next").exists(),
            ch_b.dir.join(format!("cmd.{fg_seq}")).exists(),
            fg_status_path.exists(),
            bounded_stderr()
        );
        win.harness.take_wake(Duration::from_millis(20));
    }
    let ready_snap: Value =
        serde_json::from_str(&fs::read_to_string(&ready_file).expect("read ready")).expect("json");
    let fg_pid = ready_snap["pid"].as_i64().expect("fg pid");
    let fg_pgid = ready_snap["pgid"].as_i64().expect("fg pgid");
    let fg_tcpg = ready_snap["tcgetpgrp"].as_i64().expect("fg tcgetpgrp");
    assert_eq!(
        fg_pgid, fg_tcpg,
        "Tab B logger must actually own the foreground PTY process group: {ready_snap}"
    );

    // Confirm Tab B is active and Rusterm reports working status via OSC 7501.
    let deadline_working = Instant::now() + PATIENCE;
    loop {
        let tabs_b = win.rpc_ok("tab.list", json!({}));
        let b_entry = tabs_b["tabs"]
            .as_array()
            .expect("tabs")
            .iter()
            .find(|t| t["session_id"].as_u64() == Some(sid_b))
            .cloned()
            .unwrap_or_else(|| panic!("Tab B missing from tab.list: {tabs_b}"));
        assert_eq!(
            b_entry["active"].as_bool(),
            Some(true),
            "Tab B must be focused before typing live draft: {tabs_b}"
        );
        if b_entry["status"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("running") || s.eq_ignore_ascii_case("working"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline_working,
            "Rusterm did not observe OSC 7501 working status on Tab B: {b_entry}"
        );
        win.harness.take_wake(Duration::from_millis(20));
    }
    win.harness
        .runtime_mut()
        .dispatch(Event::Text(draft_text.into()))
        .expect("type live draft into Tab B");

    let send_probe = |win: &mut ControlWindow, nonce: &str| -> Value {
        let probe = fg_dir.join(format!("probe.{nonce}"));
        let ack = fg_dir.join(format!("ack.{nonce}"));
        fs::write(&probe, nonce).expect("write probe");
        win.wait_file(&ack);
        serde_json::from_str(&fs::read_to_string(&ack).expect("read ack")).expect("parse ack")
    };

    // Pre-send live nonce probe: prove real draft arrived with zero Enter/extra bytes
    // and is also visible via `tab.read`.
    let deadline_draft = Instant::now() + PATIENCE;
    let mut probe_idx = 0u64;
    let ack_pre = loop {
        probe_idx += 1;
        let ack = send_probe(&mut win, &format!("pre-{probe_idx}"));
        if ack["draft"].as_str() == Some(draft_text) {
            break ack;
        }
        assert!(
            Instant::now() < deadline_draft,
            "live draft did not appear in Tab B foreground PTY: {ack}"
        );
        win.harness.take_wake(Duration::from_millis(20));
    };
    let read_b_screen = win.rpc_ok("tab.read", json!({ "session_id": sid_b, "lines": 20 }));
    assert!(
        read_b_screen.to_string().contains(draft_text),
        "live draft must be visible via tab.read before switching focus: {read_b_screen}"
    );
    assert_eq!(ack_pre["pid"].as_i64(), Some(fg_pid));
    assert_eq!(ack_pre["pgid"].as_i64(), Some(fg_pgid));
    assert_eq!(ack_pre["tcgetpgrp"].as_i64(), Some(fg_pgid));
    let baseline_bytes = ack_pre["total_bytes"].as_u64().expect("baseline bytes");
    let baseline_hex = ack_pre["raw_bytes_hex"]
        .as_str()
        .expect("baseline hex")
        .to_owned();
    assert_eq!(baseline_bytes as usize, draft_text.len());

    // Now open and focus a third tab C before sending any mail.
    let work_c = temp.sub_private("work-c-focus");
    let tab_c = win.rpc_ok(
        "tab.open",
        json!({ "cwd": work_c.to_string_lossy(), "name": "tab-c-focus", "focus": true }),
    );
    let sid_c = tab_c["session_id"].as_u64().expect("tab_c session_id");
    let tabs_before = win.rpc_ok("tab.list", json!({}));
    assert_eq!(
        tabs_before["tabs"]
            .as_array()
            .expect("tabs before")
            .iter()
            .find(|t| t["active"].as_bool() == Some(true))
            .and_then(|t| t["session_id"].as_u64()),
        Some(sid_c),
        "focus must be on third tab C before sending mail: {tabs_before}"
    );

    // Send two distinct letters from Tab A -> Tab B via real CLI and real MCP.
    let cli_canary = "QUIET_PTY_CLI_CANARY_4410";
    let mcp_canary = "QUIET_PTY_MCP_CANARY_4420";

    let cli_send = ch_a.run_in_tab(
        &mut win,
        &format!(
            "RUSTERM_SOCKET={sock} {bin} mail send {} --key quiet-cli-1 --json",
            sh_quote(&id_b)
        ),
        cli_canary.as_bytes(),
    );
    assert_eq!(cli_send.exit_code, 0, "stderr='{}'", cli_send.stderr);
    let cli_id = serde_json::from_str::<Value>(cli_send.stdout.trim()).expect("cli json")
        ["message_id"]
        .as_str()
        .expect("cli message_id")
        .to_owned();
    assert!(!cli_send.stdout.contains(cli_canary) && !cli_send.stderr.contains(cli_canary));

    let mcp_req = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "rusterm_mail_send",
                "arguments": {
                    "to": id_b,
                    "body": mcp_canary,
                    "key": "quiet-mcp-1",
                }
            }
        })
    );
    let mcp_send = ch_a.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mcp"),
        mcp_req.as_bytes(),
    );
    assert_eq!(mcp_send.exit_code, 0, "stderr='{}'", mcp_send.stderr);
    let mcp_line: Value = serde_json::from_str(mcp_send.stdout.trim()).expect("mcp line");
    let mcp_id = parse_mcp_json_text(&mcp_line)["message_id"]
        .as_str()
        .expect("mcp message_id")
        .to_owned();
    assert!(!mcp_send.stdout.contains(mcp_canary) && !mcp_send.stderr.contains(mcp_canary));

    // Confirm both letters are genuinely queued in `waiting` state.
    for mid in [&cli_id, &mcp_id] {
        let st = ch_a.run_in_tab(
            &mut win,
            &format!(
                "RUSTERM_SOCKET={sock} {bin} mail status {} --json",
                sh_quote(mid)
            ),
            b"",
        );
        assert_eq!(st.exit_code, 0, "stderr='{}'", st.stderr);
        let st_json: Value = serde_json::from_str(st.stdout.trim()).expect("status json");
        assert_eq!(st_json["summary"]["state"], json!("waiting"));
    }

    // Post-send live nonce probe while Tab B is STILL running in the foreground:
    // exact same PID/PGID/tcgetpgrp, live draft intact, ZERO new PTY bytes, focus still C.
    let ack_post = send_probe(&mut win, "post-1");
    assert_eq!(ack_post["pid"].as_i64(), Some(fg_pid));
    assert_eq!(ack_post["pgid"].as_i64(), Some(fg_pgid));
    assert_eq!(ack_post["tcgetpgrp"].as_i64(), Some(fg_pgid));
    assert_eq!(ack_post["draft"].as_str(), Some(draft_text));
    assert_eq!(
        ack_post["total_bytes"].as_u64(),
        Some(baseline_bytes),
        "mail send must inject zero new raw bytes into busy foreground PTY: {ack_post}"
    );
    assert_eq!(
        ack_post["raw_bytes_hex"].as_str(),
        Some(baseline_hex.as_str()),
        "raw PTY byte log must be identical to pre-send baseline"
    );
    let tabs_after = win.rpc_ok("tab.list", json!({}));
    assert_tabs_unchanged(&tabs_before, &tabs_after);

    // Controlled release of Tab B's foreground program, then confirm clean exit and read both letters.
    fs::write(&release_file, b"release").expect("write release");
    let fg_res = ch_b.finish_in_tab(&mut win, fg_seq);
    assert_eq!(fg_res.exit_code, 0, "fg exit stderr='{}'", fg_res.stderr);
    win.wait_file(&done_file);
    let done_snap: Value =
        serde_json::from_str(&fs::read_to_string(&done_file).expect("read done")).expect("json");
    assert_eq!(done_snap["pid"].as_i64(), Some(fg_pid));
    assert_eq!(done_snap["total_bytes"].as_u64(), Some(baseline_bytes));
    assert_eq!(done_snap["draft"].as_str(), Some(draft_text));

    let read_res = ch_b.run_in_tab(
        &mut win,
        &format!("RUSTERM_SOCKET={sock} {bin} mail read --limit 10 --key quiet-read-1 --json"),
        b"",
    );
    assert_eq!(read_res.exit_code, 0, "stderr='{}'", read_res.stderr);
    let read_json: Value = serde_json::from_str(read_res.stdout.trim()).expect("read JSON");
    assert_eq!(read_json["letters"].as_array().map(Vec::len), Some(2));
    assert!(read_res.stdout.contains(cli_canary));
    assert!(read_res.stdout.contains(mcp_canary));

    ch_a.stop();
    ch_b.stop();
}
